//! Middleware for intercepted operations: [`Spawn`], [`ModelCall`], [`ToolCall`], and
//! [`ContextUpdate`].
//!
//! Each operation declares its input and output types via [`Operation`]. A chain is a shared slice
//! of [`Middleware`] ending in a core-owned [`Terminal`]; [`Next`] walks it by index. Everything a
//! middleware needs (including the calling agent's [`Cx`] for in-loop operations) travels inside
//! the operation's input, so a middleware can rewrite any of it before calling `next`, answer
//! without calling `next`, or call `next` more than once.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::cancel::CancelScope;
use crate::content::Message;
use crate::content::ToolUse;
use crate::context::Cx;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::id::AgentId;
use crate::lineage::Lineage;
use crate::mailbox::Mailbox;
use crate::provider::Provider;
use crate::provider::Request;
use crate::provider::StopReason;
use crate::provider::Usage;
use crate::runtime::Agent;
use crate::runtime::AgentHandle;
use crate::runtime::LiveReservation;
use crate::runtime::RuntimeShared;
use crate::tool::ToolSet;
use crate::tool::ToolValue;

/// An intercepted operation, naming its input, its output, and how it fails.
pub trait Operation: Send + Sync + 'static {
    /// What a middleware receives.
    type In: Send + 'static;
    /// What the operation produces.
    type Out: Send + 'static;
    /// How the operation fails: [`Error`](enum@crate::Error), except for a [`ToolCall`].
    type Error: Send + 'static;
}

/// A layer around an [`Operation`]. Layer it on a [`Harness`](crate::HarnessBuilder) to wrap
/// every agent's chain, or on an [`Agent`] to wrap only that agent's; runtime layers run outside
/// agent layers.
#[async_trait]
pub trait Middleware<Op: Operation>: Send + Sync {
    /// Handle `input`, usually by calling `next` with it, possibly rewritten.
    async fn handle(&self, input: Op::In, next: Next<Op>) -> Result<Op::Out, Op::Error>;
}

/// The innermost step of a chain: the operation itself.
#[async_trait]
pub trait Terminal<Op: Operation>: Send + Sync {
    /// Perform the operation.
    async fn run(&self, input: Op::In) -> Result<Op::Out, Op::Error>;
}

/// The remainder of a middleware chain. Cheap to clone, so a middleware can retry by running a
/// clone more than once.
pub struct Next<Op: Operation> {
    chain: Arc<[Arc<dyn Middleware<Op>>]>,
    index: usize,
    terminal: Arc<dyn Terminal<Op>>,
}

impl<Op: Operation> Clone for Next<Op> {
    fn clone(&self) -> Self {
        Self { chain: self.chain.clone(), index: self.index, terminal: self.terminal.clone() }
    }
}

impl<Op: Operation> Next<Op> {
    /// A chain that runs `chain` outermost-first, then `terminal`.
    pub fn new(chain: Arc<[Arc<dyn Middleware<Op>>]>, terminal: Arc<dyn Terminal<Op>>) -> Self {
        Self { chain, index: 0, terminal }
    }

    /// Run the rest of the chain on `input`.
    pub async fn run(self, input: Op::In) -> Result<Op::Out, Op::Error> {
        match self.chain.get(self.index).cloned() {
            Some(head) => {
                let next = Next { index: self.index + 1, ..self };
                head.handle(input, next).await
            }
            None => self.terminal.run(input).await,
        }
    }
}

/// Runtime-level middleware wraps per-agent middleware.
pub(crate) fn compose<Op: Operation>(
    runtime: &[Arc<dyn Middleware<Op>>],
    agent: &[Arc<dyn Middleware<Op>>],
    terminal: Arc<dyn Terminal<Op>>,
) -> Next<Op> {
    Next::new(runtime.iter().chain(agent).cloned().collect(), terminal)
}

/// Spawning an agent.
pub struct Spawn;
impl Operation for Spawn {
    type In = SpawnReq;
    type Out = AgentHandle;
    type Error = Error;
}

/// A spawn. Middleware may rewrite `agent` and `seed`; the other facts are read-only, because the
/// runtime relies on them matching the journal and the agent tree.
pub struct SpawnReq {
    /// The agent to spawn. Layers a spawn middleware adds to it, as with
    /// [`Agent::layer_model`], run inside the runtime's layers and the agent's own, in the order
    /// they are added.
    pub agent: Agent,
    /// Messages that start the agent's history after its
    /// [`instructions`](crate::Agent::instructions), journaled with its `AgentSpawned`. For a
    /// resumed agent they follow the resumed history.
    pub seed: Vec<Arc<Message>>,
    pub(crate) resumed: Option<Vec<Arc<Message>>>,
    pub(crate) repair: Option<Arc<Message>>,
    pub(crate) resumed_turn: Option<u32>,
    pub(crate) last_reply: Option<LastReply>,
    pub(crate) lineage: Lineage,
    pub(crate) tool_use: Option<String>,
    pub(crate) live_agents: usize,
    pub(crate) inbox: Option<Mailbox>,
    pub(crate) parent_scope: CancelScope,
    /// Held until the agent finishes, so the spawn scopes it joined wait for it.
    pub(crate) scopes: Vec<TaskTrackerToken>,
    pub(crate) runtime: Arc<RuntimeShared>,
    pub(crate) reservation: LiveReservation,
    pub(crate) _running: TaskTrackerToken,
}

impl SpawnReq {
    /// For a resumed agent, the history recovered from its journal, which is not journaled again.
    /// `None` for a new agent.
    pub fn resumed(&self) -> Option<&[Arc<Message>]> {
        self.resumed.as_deref()
    }

    /// The new agent's ancestors, nearest first. Reported as `AgentSpawned::lineage`.
    pub fn lineage(&self) -> &Lineage {
        &self.lineage
    }

    /// The parent's tool use whose call is spawning the agent; `None` if no tool is. Reported as
    /// `AgentSpawned::tool_use`.
    pub fn tool_use(&self) -> Option<&str> {
        self.tool_use.as_deref()
    }

    /// The new agent's parent; `None` for a root agent.
    pub fn parent(&self) -> Option<AgentId> {
        self.lineage.parent()
    }

    /// 1 for a root agent, parent depth + 1 for any other.
    pub fn depth(&self) -> usize {
        self.lineage.depth()
    }

    /// Live agents in this runtime, counting the one being spawned. Its slot is reserved before
    /// the spawn chain runs and released if the spawn fails, so concurrent spawns see distinct
    /// counts.
    pub fn live_agents(&self) -> usize {
        self.live_agents
    }

    /// The mailbox the agent adopts, taking its id: one reserved with
    /// [`SpawnBuilder::inbox`](crate::SpawnBuilder::inbox), or the resumed agent's own. `None`
    /// when the agent gets a fresh id.
    pub fn inbox(&self) -> Option<&Mailbox> {
        self.inbox.as_ref()
    }
}

/// Calling the model.
pub struct ModelCall;
impl Operation for ModelCall {
    type In = ModelCallReq;
    type Out = Outcome;
    type Error = Error;
}

/// A model call. The terminal streams `request` through `provider`; middleware may replace
/// either. A middleware that replaces `provider` also decides what to do with
/// [`ModelParams::extra`](crate::ModelParams::extra), which was written for the agent's own
/// provider.
///
/// Which of the reply's tool uses run is bound by the request the policy made, not by this one:
/// a middleware that removes a tool from `request.tools` only stops offering it, and a model
/// that calls it anyway has it run. To forbid a tool, refuse its calls in tool middleware.
#[derive(Clone)]
pub struct ModelCallReq {
    /// What to send.
    pub request: Request,
    /// Where to send it.
    pub provider: Arc<dyn Provider>,
    /// The calling agent's context.
    pub cx: Cx,
}

/// The result of a model call. One a session returns also carries the tools the policy's request
/// let the model call, which bind [`Session::dispatch`](crate::Session::dispatch); clones keep
/// them, and an outcome built with [`new`](Self::new) has none, so every tool runs.
#[derive(Clone)]
pub struct Outcome {
    /// The assistant reply, appended to the agent's history. Its tool uses are the ones
    /// [`Session::step`](crate::Session::step) dispatches.
    pub message: Arc<Message>,
    /// Why the model stopped.
    pub stop: StopReason,
    /// Tokens the call used.
    pub usage: Usage,
    pub(crate) offered: Option<Arc<[String]>>,
}

/// The latest reply appended to an agent's history, as [`Session::last_reply`] reports it.
///
/// [`Session::last_reply`]: crate::Session::last_reply
#[derive(Clone)]
pub struct LastReply {
    /// The reply, why the model stopped, and the usage of the call that produced it. A context
    /// checkpoint may since have rewritten the message.
    pub outcome: Outcome,
    /// Whether `outcome.usage` measures the current history: the request that produced the reply
    /// held every message of the history before it, as the same messages and in order, its usage
    /// is not zero, and no checkpoint or resume has happened since. Its input and output tokens
    /// are then the size of the history through the reply, plus whatever the request added, such
    /// as an injected system prompt, retrieved context, or tool schemas. Output tokens can also
    /// count reasoning the provider does not return in the message, so the count can overstate
    /// the history.
    pub measures_context: bool,
}

impl Outcome {
    /// An outcome of `message`, which stopped for `stop` and used `usage`.
    pub fn new(message: Arc<Message>, stop: StopReason, usage: Usage) -> Self {
        Self { message, stop, usage, offered: None }
    }

    /// The reply's tool uses, in order.
    pub fn tool_uses(&self) -> Vec<&ToolUse> {
        self.message.tool_uses()
    }
}

/// Calling a tool.
pub struct ToolCall;
impl Operation for ToolCall {
    type In = ToolInvoke;
    type Out = ToolValue;
    type Error = ToolError;
}

/// A tool call. The terminal looks `name` up in `tools` and calls it with `input`; an unknown
/// name fails the call. Middleware sees every call, including ones naming no known tool.
///
/// Middleware may rewrite every public field. The call id is read-only: the result of a call
/// answering the model is always paired with the tool use the model issued.
#[derive(Clone)]
pub struct ToolInvoke {
    pub(crate) id: String,
    /// The tool to call.
    pub name: String,
    /// The tool's arguments.
    pub input: Value,
    /// The tools `name` is looked up in: for a call answering the model, the agent's tools that
    /// the reply's request let the model call (see [`Session::call`](crate::Session::call)).
    pub tools: Arc<ToolSet>,
    /// The calling agent's context.
    pub cx: Cx,
}

impl ToolInvoke {
    /// This call's id: the id of the model's tool use it answers, or a fresh one for a call made
    /// with [`Cx::invoke_tool`].
    pub fn id(&self) -> &str {
        &self.id
    }

    /// How many tool calls this one is nested in, which is its `cx`'s
    /// [`tool_depth`](Cx::tool_depth). The model's tool use a nested call serves is its `cx`'s
    /// [`tool_use_id`](Cx::tool_use_id).
    pub fn depth(&self) -> u32 {
        self.cx.tool_depth()
    }
}

/// Rewriting an agent's history before a model step, run by
/// [`Session::build_request`](crate::Session::build_request). The terminal returns the
/// messages unchanged. When the chain's result differs from the history, the session checkpoints
/// it once, after every layer has returned, so a layer may call `next` more than once.
pub struct ContextUpdate;
impl Operation for ContextUpdate {
    type In = ContextUpdateReq;
    type Out = Vec<Arc<Message>>;
    type Error = Error;
}

/// The history to rewrite. Changing it changes the agent's history durably, so a layer decides
/// what the model must keep seeing, such as system instructions and the latest request.
#[derive(Clone)]
pub struct ContextUpdateReq {
    /// The agent's history. Returning it unchanged writes no checkpoint.
    pub messages: Vec<Arc<Message>>,
    /// The latest reply in the history, to size it from the provider's own token count; see
    /// [`LastReply::measures_context`].
    pub last_reply: Option<LastReply>,
    /// The agent's context.
    pub cx: Cx,
}
