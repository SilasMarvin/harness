//! Middleware for intercepted operations: [`Spawn`], [`ModelCall`], [`ToolCall`], and
//! [`ContextUpdate`].
//!
//! Each operation declares its input and output types via [`Operation`]. A chain is a shared slice
//! of [`Middleware`] ending in a core-owned [`Terminal`]; [`Next`] walks it by index. Everything a
//! middleware needs (including the calling agent's [`Cx`] for in-loop operations) travels inside
//! the operation's input, so a middleware can rewrite any of it before calling `next`, answer
//! without calling `next`, or call `next` more than once.
//!
//! A gate, such as an approval step or a confinement rule, is a tool middleware that returns an
//! error instead of calling `next`. The model reads the error as the tool's result:
//!
//! ```
//! use async_trait::async_trait;
//! use harness_core::ToolError;
//! use harness_core::ToolValue;
//! use harness_core::middleware::Middleware;
//! use harness_core::middleware::Next;
//! use harness_core::middleware::ToolCall;
//! use harness_core::middleware::ToolCallReq;
//!
//! struct NoBash;
//!
//! #[async_trait]
//! impl Middleware<ToolCall> for NoBash {
//!     async fn handle(
//!         &self,
//!         req: ToolCallReq,
//!         next: Next<ToolCall>,
//!     ) -> Result<ToolValue, ToolError> {
//!         if req.name == "bash" {
//!             return Err(ToolError::message("bash is not allowed here"));
//!         }
//!         next.run(req).await
//!     }
//! }
//! ```

use std::mem::Discriminant;
use std::sync::Arc;
use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::Value;

use crate::agent::Agent;
use crate::agent::AgentHandle;
use crate::content::Message;
use crate::cx::Cx;
use crate::driver::Under;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::foreign::Shared;
use crate::harness::LiveReservation;
use crate::harness::RuntimeShared;
use crate::lineage::Lineage;
use crate::mailbox::InboxReservation;
use crate::provider::ModelRequest;
use crate::provider::Provider;
use crate::provider::UsageMeter;
use crate::session::LastReply;
use crate::session::Outcome;
use crate::spawn::Lifetime;
use crate::spawn::Resume;
use crate::tool::ToolSet;
use crate::tool::ToolValue;
use crate::watched::Signal;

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
    chain: Arc<[Layer<Op>]>,
    index: usize,
    terminal: Shared<dyn Terminal<Op>>,
}

/// One layer of a chain.
pub(crate) type Layer<Op> = Shared<dyn Middleware<Op>>;

impl<Op: Operation> Clone for Next<Op> {
    fn clone(&self) -> Self {
        Self { chain: self.chain.clone(), index: self.index, terminal: self.terminal.clone() }
    }
}

impl<Op: Operation> Next<Op> {
    /// A chain that runs `chain` outermost-first, then `terminal`.
    pub fn new(chain: Arc<[Arc<dyn Middleware<Op>>]>, terminal: Arc<dyn Terminal<Op>>) -> Self {
        Self::of(chain.iter().cloned().map(Layer::new), terminal)
    }

    fn of(layers: impl Iterator<Item = Layer<Op>>, terminal: Arc<dyn Terminal<Op>>) -> Self {
        Self { chain: layers.collect(), index: 0, terminal: Shared::new(terminal) }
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
    runtime: &[Layer<Op>],
    agent: &[Layer<Op>],
    terminal: Arc<dyn Terminal<Op>>,
) -> Next<Op> {
    Next::of(runtime.iter().chain(agent).cloned(), terminal)
}

/// Spawning an agent.
pub struct Spawn;
impl Operation for Spawn {
    type In = SpawnReq;
    type Out = AgentHandle;
    type Error = Error;
}

/// A spawn. Middleware may rewrite `agent`; the other facts are read-only.
pub struct SpawnReq {
    /// The agent to spawn. Layers a spawn middleware adds to it, as with
    /// [`Agent::layer_model`], run inside the runtime's layers and the agent's own, in the order
    /// they are added.
    pub agent: Agent,
    /// Messages that start the agent's history after its instructions, journaled with its
    /// `AgentSpawned`. For a resumed agent they follow the resumed history.
    pub(crate) seed: Vec<Arc<Message>>,
    /// For a resumed agent, what its journal holds.
    pub(crate) resume: Option<Resume>,
    pub(crate) lineage: Lineage,
    pub(crate) lifetime: Lifetime,
    pub(crate) tool_use: Option<String>,
    /// The usage of the parent the new agent's model calls also count toward.
    pub(crate) parent_usage: Option<Arc<UsageMeter>>,
    pub(crate) live_agent_count: usize,
    pub(crate) inbox: Option<InboxReservation>,
    /// The scope that ends it, `None` under the runtime.
    pub(crate) under: Option<Under>,
    pub(crate) runtime: Arc<RuntimeShared>,
    pub(crate) live: LiveReservation,
    /// Fires once nobody waits for the spawn.
    pub(crate) over: Arc<Signal>,
    /// The kind of error the start itself fails with.
    pub(crate) failed: Arc<OnceLock<Discriminant<Error>>>,
}

impl SpawnReq {
    /// The new agent's ancestors, nearest first. Reported as `AgentSpawned::lineage`.
    pub fn lineage(&self) -> &Lineage {
        &self.lineage
    }

    /// The name of [`agent`](Self::agent) as it stands, if it has one. Reported as
    /// `AgentSpawned::name`.
    pub fn name(&self) -> Option<&str> {
        self.agent.name.as_deref()
    }

    /// What will end the new agent. Reported as `AgentSpawned::lifetime`.
    pub fn lifetime(&self) -> Lifetime {
        self.lifetime
    }

    /// Live agents in this runtime, counting the one being spawned. Its slot is reserved before
    /// the spawn chain runs and released if the spawn fails, so concurrent spawns see distinct
    /// counts.
    pub fn live_agent_count(&self) -> usize {
        self.live_agent_count
    }
}

/// Calling the model.
pub struct ModelCall;
impl Operation for ModelCall {
    type In = ModelCallReq;
    type Out = Outcome;
    type Error = Error;
}

/// A model call. The terminal streams `request` through `provider`, to the provider's
/// [`model`](Provider::model); middleware may replace either. A middleware that replaces
/// `provider` also decides what to do with [`ModelParams::extra`](crate::ModelParams::extra),
/// which was written for the agent's own provider.
///
/// Which of the reply's tool uses run is bound by the request the policy made, not by this one:
/// a middleware that removes a tool from `request.tools` only stops offering it, and a model
/// that calls it anyway has it run. To forbid a tool, refuse its calls in tool middleware.
///
/// Only the request changes, not the history. So a middleware changes the messages and tools alike
/// in every request of a conversation, or a provider that
/// [binds reasoning](crate::without_bound_thinking) to what came before it refuses a later one. A
/// note for one turn belongs in the history, by way of [`ContextUpdate`].
#[derive(Clone)]
pub struct ModelCallReq {
    /// What to send.
    pub request: ModelRequest,
    /// Where to send it.
    pub provider: Arc<dyn Provider>,
    /// The turn it attempts, one more than [`Cx::turn`]; `None` for a
    /// [`Session::sample`](crate::Session::sample), which counts none.
    pub turn: Option<u32>,
    /// The calling agent's [`Cx`].
    pub cx: Cx,
}

/// Calling a tool.
pub struct ToolCall;
impl Operation for ToolCall {
    type In = ToolCallReq;
    type Out = ToolValue;
    type Error = ToolError;
}

/// A tool call. The terminal looks `name` up in `tools` and calls it with `input`; an unknown
/// name fails the call. Middleware sees every call, including ones naming no known tool.
///
/// Middleware may rewrite every public field. The call id is read-only: the result of a call
/// answering the model is always paired with the tool use the model issued.
#[derive(Clone)]
pub struct ToolCallReq {
    pub(crate) id: String,
    /// The tool to call.
    pub name: String,
    /// The tool's arguments.
    pub input: Value,
    /// The tools `name` is looked up in: for a call answering the model, the agent's tools that
    /// the reply's request let the model call (see [`Session::call`](crate::Session::call)).
    pub tools: Arc<ToolSet>,
    /// The calling agent's [`Cx`].
    pub cx: Cx,
}

impl ToolCallReq {
    /// This call's id: the id of the model's tool use it answers, or a fresh one for a call made
    /// with [`Cx::invoke_tool`].
    pub fn id(&self) -> &str {
        &self.id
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
/// what the model must keep seeing, such as system instructions and the latest request. One that
/// changes a message, or leaves out one that others follow, also takes out the reasoning after it;
/// see [`without_bound_thinking`](crate::without_bound_thinking).
#[derive(Clone)]
pub struct ContextUpdateReq {
    /// The agent's history. Returning it unchanged writes no checkpoint.
    pub history: Vec<Arc<Message>>,
    /// The latest reply in the history, to size it from the provider's own token count; see
    /// [`LastReply::measures_context`].
    pub last_reply: Option<LastReply>,
    /// The agent's [`Cx`].
    pub cx: Cx,
}
