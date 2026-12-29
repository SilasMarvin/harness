//! Spawn and resume builders.
//!
//! `Harness::spawn(agent)` and `Cx::spawn(agent, lifetime)` both return a [`SpawnBuilder`], which
//! collects the seed (a prompt or messages) and an optional inbox, then spawns at `execute()`
//! time. The two differ in the lineage and cancel scope they give the new agent.
//! `Harness::resume(id, agent)` returns a [`ResumeBuilder`], which continues an agent from its
//! journal.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use futures::TryStreamExt;
use serde::Deserialize;
use serde::Serialize;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::agent::Agent;
use crate::agent::AgentHandle;
use crate::cancel::CancelScope;
use crate::content::Block;
use crate::content::Message;
use crate::content::Role;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::content::text_content;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::event::AgentFinished;
use crate::harness::Harness;
use crate::harness::RuntimeShared;
use crate::harness::panic_message;
use crate::id::AgentId;
use crate::journal::Record;
use crate::journal::Replay;
use crate::journal::is_open;
use crate::journal::replay;
use crate::lineage::Lineage;
use crate::mailbox::InboxReservation;
use crate::middleware::SpawnReq;
use crate::middleware::compose;
use crate::provider::UsageMeter;
use crate::session::LastReply;
use crate::session::UNKNOWN_OUTCOME;
use crate::subscription::Event;
use crate::tool::ToolSet;
use crate::tool::UnansweredCall;
use crate::writer::Writer;

/// What a sub-agent spawned with [`Cx::spawn`](crate::Cx::spawn) runs under, and so what ends it.
/// Cancelling the spawning agent cancels a sub-agent of any lifetime but `Detached`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    /// The call the `Cx` was handed to: a tool call, model call or context update. When the call
    /// ends, the sub-agent is cancelled, and the call's result waits until it has finished. An
    /// agent's own `Cx`, as its policy holds, belongs to no call: spawning through it with
    /// `Call` fails with [`Error::InvalidSpawn`].
    Call,
    /// The spawning agent, which cancels the sub-agent and waits for it when it finishes.
    Agent,
    /// The runtime: the sub-agent keeps its place in the tree (its lineage names its parent) but
    /// outlives the call and the agent that spawned it, and only its own cancel or shutdown stops
    /// it. A root agent and a resumed agent run this way.
    Detached,
}

/// What a [`SpawnBuilder`] spawns from.
enum Spawner<'a> {
    /// A root agent of this runtime.
    Harness(&'a Harness),
    /// A sub-agent of the agent this `Cx` belongs to.
    Cx(&'a crate::cx::Cx, Lifetime),
}

/// Spawn `agent` as a sub-agent of the agent `cx` belongs to, under `lifetime`.
async fn spawn_from_cx(
    cx: &crate::cx::Cx,
    lifetime: Lifetime,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    inbox: Option<InboxReservation>,
) -> Result<AgentHandle> {
    let scope = match lifetime {
        Lifetime::Detached => None,
        Lifetime::Agent => Some(&cx.inner.children),
        Lifetime::Call if cx.is_agents_own() => {
            return Err(Error::InvalidSpawn(
                "Lifetime::Call through an agent's own Cx, which belongs to no call".into(),
            ));
        }
        Lifetime::Call => Some(cx.spawn_scope()),
    };
    let (scope, scopes) = match scope {
        None => (cx.inner.rt.root.clone(), Vec::new()),
        Some(scope) => {
            let cancel = scope.cancel_scope();
            let Some(tokens) = scope.admit() else {
                // Closed on purpose, as when its call ended, unless only the shutdown closed it.
                return Err(match cancel.cause() {
                    Some(_) => Error::Cancelled,
                    None => Error::ShutDown,
                });
            };
            (cancel.clone(), tokens)
        }
    };
    let tool_use = cx.tool_use_id().map(str::to_string);
    let usage = Some(cx.inner.usage.clone());
    let parent = Parent { lineage: cx.child_lineage(), lifetime, scope, scopes, tool_use, usage };
    run_spawn(&cx.inner.rt, agent, seed, None, parent, inbox).await
}

/// The error an abandoned agent's `AgentFinished` holds.
const ABANDONED: &str = "abandoned: finished without running after its process stopped";

/// See [`Harness::abandon`].
pub(crate) async fn abandon(runtime: &RuntimeShared, id: AgentId) -> Result<()> {
    let _running = runtime.tasks.token();
    if runtime.tasks.is_closed() {
        return Err(Error::ShutDown);
    }
    // Held until the `AgentFinished` is journaled, so nothing in this runtime resumes the agent
    // meanwhile.
    let events = Some(Arc::downgrade(&runtime.events));
    let _claim = InboxReservation::adopt(runtime.router.clone(), id, events)?;
    let records = load_records(runtime, id).await?;
    if records.is_empty() {
        return Err(Error::NotJournaled(id));
    }
    if !is_open(records) {
        return Err(Error::AlreadyFinished(id));
    }
    let finished = AgentFinished {
        agent: id,
        message: None,
        error: Some(ABANDONED.into()),
        cancel_cause: None,
    };
    Writer::new().record(runtime, vec![Arc::new(finished.into())]).await
}

/// The latest context checkpoint and its suffix, or the complete agent stream.
async fn load_records(runtime: &RuntimeShared, id: AgentId) -> Result<Vec<Record>> {
    runtime.journal().load_resume(id).try_collect().await.map_err(journal_error)
}

fn journal_error(e: Error) -> Error {
    match e {
        Error::Journal(_) => e,
        other => Error::Journal(other.to_string()),
    }
}

/// Checkpoints carry the original lineage even when earlier spawn records are skipped.
fn first_lineage(records: &[Record]) -> Lineage {
    records
        .iter()
        .find_map(|r| match &*r.event {
            Event::ContextCheckpoint(checkpoint) => Some(checkpoint.lineage.clone()),
            Event::AgentSpawned(spawned) => Some(spawned.lineage.clone()),
            _ => None,
        })
        .unwrap_or_else(Lineage::root)
}

/// The history, latest reply, turn count and repair to resume from.
fn resume_context(records: &[Record], agent: AgentId) -> Result<Resume> {
    let Replay { history, last_reply, turn, interrupted } = replay(records, Some(agent))?;
    let unanswered = unanswered(agent, &history)?;
    let read = ResumeRead {
        first: records.iter().map(|r| r.seq).min().unwrap_or(0),
        through: records.iter().map(|r| r.seq).max().unwrap_or(0),
    };
    Ok(Resume { history, unanswered, last_reply, turn, interrupted, read })
}

/// The sequences of the first and last records a resume read.
#[derive(Clone, Copy)]
pub(crate) struct ResumeRead {
    first: u64,
    through: u64,
}

/// Fails if the records a resume of `agent` reads have changed since `read`, but for the
/// `AgentSpawned` the resume has just journaled: another runtime wrote to the agent, or its
/// records were removed, between the resume's read and its `AgentSpawned`, so the history it read
/// is stale.
pub(crate) async fn check_unchanged(
    runtime: &RuntimeShared,
    agent: AgentId,
    read: ResumeRead,
) -> Result<()> {
    let records = load_records(runtime, agent).await?;
    let mut later = records.iter().filter(|r| r.seq > read.through);
    match (later.next(), later.next()) {
        (Some(only), None) if matches!(*only.event, Event::AgentSpawned(_)) => {}
        (None, _) => {
            return Err(Error::Journal(format!(
                "agent {agent}: the journal did not return the resume's AgentSpawned after \
                 appending it"
            )));
        }
        _ => {
            return Err(Error::Journal(format!(
                "agent {agent} was written to by another runtime while it was being resumed; \
                 resume it again"
            )));
        }
    }
    if records.first().map(|r| r.seq) != Some(read.first) {
        return Err(Error::Journal(format!(
            "agent {agent}'s records were removed while it was being resumed; resume it again"
        )));
    }
    Ok(())
}

/// `history` with its leading system message replaced by `instructions`, or with `instructions`
/// inserted at its head when it does not start with one. `None` when it already starts with
/// `instructions`.
pub(crate) fn with_instructions(
    history: &[Arc<Message>],
    instructions: &Arc<Message>,
) -> Result<Option<Vec<Arc<Message>>>> {
    let kept = match history.first() {
        Some(first) if first.role == Role::System => {
            if serde_json::to_value(first)? == serde_json::to_value(instructions)? {
                return Ok(None);
            }
            &history[1..]
        }
        _ => history,
    };
    Ok(Some(std::iter::once(instructions.clone()).chain(kept.iter().cloned()).collect()))
}

/// The tool uses at the end of `history` that no tool result answers, as when the agent stopped
/// mid-dispatch. Fails when an unanswered tool use is followed by anything but tool messages,
/// because results appended after that cannot directly follow their tool use.
fn unanswered(agent: AgentId, history: &[Arc<Message>]) -> Result<Vec<ToolUse>> {
    let mut pending: Vec<ToolUse> = Vec::new();
    for (i, message) in history.iter().enumerate() {
        if !pending.is_empty() && message.role != Role::Tool {
            return Err(Error::Journal(format!(
                "agent {agent}: tool uses {pending:?} are unanswered before message {i}; resuming \
                 cannot place results for them"
            )));
        }
        for block in &message.content {
            match block {
                Block::ToolUse(tool_use) => pending.push(tool_use.clone()),
                Block::ToolResult(result) => pending.retain(|tool_use| tool_use.id != result.id),
                Block::Text(_)
                | Block::Image(_)
                | Block::Json(_)
                | Block::Thinking(_)
                | Block::RedactedThinking(_)
                | Block::Custom(_) => {}
            }
        }
    }
    Ok(pending)
}

/// A tool message answering each of `agent`'s `unanswered` tool uses with the result its tool
/// recovers ([`DynTool::recover`](crate::DynTool::recover)), or an `unknown outcome` error result.
/// `None` when there are none.
pub(crate) async fn recovered_results(
    runtime: &RuntimeShared,
    agent: AgentId,
    tools: &ToolSet,
    unanswered: Vec<ToolUse>,
) -> Option<Arc<Message>> {
    if unanswered.is_empty() {
        return None;
    }
    let mut results = Vec::with_capacity(unanswered.len());
    for tool_use in unanswered {
        let id = tool_use.id.clone();
        let recovered = match tools.get(&tool_use.name) {
            Some(tool) => {
                let call = UnansweredCall { agent, tool_use, journal: runtime.journal() };
                AssertUnwindSafe(async move { tool.recover(call).await }).catch_unwind().await
            }
            None => Ok(None),
        };
        let (content, is_error) = match recovered {
            Ok(Some(Ok(value))) => (value.into_content(), false),
            Ok(Some(Err(ToolError::Failed(value)))) => (value.into_content(), true),
            Ok(Some(Err(ToolError::Cancelled(_))) | None) => (text_content(UNKNOWN_OUTCOME), true),
            Err(panic) => {
                let message = format!("tool panicked while recovering: {}", panic_message(&panic));
                (text_content(message), true)
            }
        };
        results.push(ToolResult { id, content, is_error });
    }
    Some(Arc::new(Message::tool_results(results)))
}

/// A resumed agent's journaled history, the tool uses it left unanswered, its latest reply, its
/// turn count, and whether its latest work ended in an interrupt.
struct Resume {
    history: Vec<Arc<Message>>,
    unanswered: Vec<ToolUse>,
    last_reply: Option<LastReply>,
    turn: u32,
    interrupted: bool,
    read: ResumeRead,
}

/// Where a new agent sits in the agent tree: its lineage, what ends it, the scope its own is a
/// child of, its admission to the spawn scopes that wait for it, the parent's tool use that
/// spawned it, and the usage of the parent it counts toward.
struct Parent {
    lineage: Lineage,
    lifetime: Lifetime,
    scope: CancelScope,
    scopes: Vec<TaskTrackerToken>,
    tool_use: Option<String>,
    usage: Option<Arc<UsageMeter>>,
}

impl Parent {
    /// A place under `harness`'s runtime, with `lineage`.
    fn root(harness: &Harness, lineage: Lineage) -> Self {
        Self {
            lineage,
            lifetime: Lifetime::Detached,
            scope: harness.shared.root.clone(),
            scopes: Vec::new(),
            tool_use: None,
            usage: None,
        }
    }
}

/// Runs the runtime's spawn middleware, then the child agent's, then the spawn terminal. Fails
/// with [`Error::ShutDown`] once the runtime is shutting down.
async fn run_spawn(
    runtime: &Arc<RuntimeShared>,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    resume: Option<Resume>,
    parent: Parent,
    inbox: Option<InboxReservation>,
) -> Result<AgentHandle> {
    // Holding a tracker token keeps `shutdown` waiting for this spawn; the terminal checks again
    // for a shutdown that began after this check.
    let running = runtime.tasks.token();
    if runtime.tasks.is_closed() {
        return Err(Error::ShutDown);
    }
    let chain = compose(&runtime.spawn_mw, &agent.spawn_mw, runtime.spawn_terminal.clone());
    let (reservation, live_agents) = runtime.reserve_live();
    let (resumed, unanswered, last_reply, resumed_turn, resumed_read, resumed_interrupted) =
        match resume {
            Some(Resume { history, unanswered, last_reply, turn, interrupted, read }) => {
                (Some(history), unanswered, last_reply, Some(turn), Some(read), interrupted)
            }
            None => (None, Vec::new(), None, None, None, false),
        };
    let req = SpawnReq {
        agent,
        seed,
        resumed,
        unanswered,
        last_reply,
        resumed_turn,
        resumed_read,
        resumed_interrupted,
        lineage: parent.lineage,
        lifetime: parent.lifetime,
        tool_use: parent.tool_use,
        parent_usage: parent.usage,
        live_agent_count: live_agents,
        inbox,
        parent_scope: parent.scope,
        scopes: parent.scopes,
        runtime: runtime.clone(),
        reservation,
        _running: running,
    };
    chain.run(req).await
}

/// Builder for a pending spawn. Constructed by
/// [`Harness::spawn`](crate::harness::Harness::spawn) or
/// [`Cx::spawn`](crate::cx::Cx::spawn). Optionally build the seed with
/// [`prompt`](Self::prompt) and [`seed`](Self::seed), and set [`inbox`](Self::inbox), then call
/// [`execute`](Self::execute) to spawn.
///
/// The seed starts the agent's history, after the agent's
/// [`instructions`](crate::Agent::instructions), and is journaled with its `AgentSpawned`. It may
/// be empty, as for an agent that waits for deliveries.
pub struct SpawnBuilder<'a> {
    spawner: Spawner<'a>,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    inbox: Option<&'a InboxReservation>,
}

impl<'a> SpawnBuilder<'a> {
    pub(crate) fn root(harness: &'a Harness, agent: Agent) -> Self {
        Self::new(Spawner::Harness(harness), agent)
    }

    pub(crate) fn sub_agent(cx: &'a crate::cx::Cx, agent: Agent, lifetime: Lifetime) -> Self {
        Self::new(Spawner::Cx(cx, lifetime), agent)
    }

    fn new(spawner: Spawner<'a>, agent: Agent) -> Self {
        Self { spawner, agent, seed: Vec::new(), inbox: None }
    }

    /// Append a user message built from `prompt` to the seed.
    pub fn prompt(mut self, p: impl Into<String>) -> Self {
        self.seed.push(Arc::new(Message::user(p)));
        self
    }

    /// Append `messages` to the seed.
    pub fn seed(mut self, messages: Vec<Arc<Message>>) -> Self {
        self.seed.extend(messages);
        self
    }

    /// Spawn the agent into a [`InboxReservation`], reserved under a fresh id or a chosen one.
    /// The agent takes the reservation's id, so sends to that id made before the spawn reach it.
    /// See [`InboxReservation`] for what a failed spawn leaves and when a spawn into it fails.
    pub fn inbox(mut self, m: &'a InboxReservation) -> Self {
        self.inbox = Some(m);
        self
    }

    /// Spawn the agent. Returns the [`AgentHandle`] for the new agent. Fails with
    /// [`Error::ShutDown`] once [`Harness::shutdown`] has been called, with
    /// [`Error::AlreadyJournaled`] when the journal already holds records of the reservation's id,
    /// and as [`Cx::spawn`](crate::Cx::spawn) says for a sub-agent.
    pub async fn execute(self) -> Result<AgentHandle> {
        let Self { spawner, agent, seed, inbox } = self;
        let inbox = inbox.map(InboxReservation::share);
        match spawner {
            Spawner::Harness(harness) => {
                let parent = Parent::root(harness, Lineage::root());
                run_spawn(&harness.shared, agent, seed, None, parent, inbox).await
            }
            Spawner::Cx(cx, lifetime) => spawn_from_cx(cx, lifetime, agent, seed, inbox).await,
        }
    }
}

/// Builder for continuing an agent from its journal. Constructed by
/// [`Harness::resume`](crate::Harness::resume). Optionally give the agent new input with
/// [`prompt`](Self::prompt) and [`seed`](Self::seed), then call [`execute`](Self::execute).
///
/// The resumed agent takes the id it is resumed from and the lineage of its first
/// `AgentSpawned`, and starts from its [`history`](crate::history) in the journal, which is not
/// journaled again. If that history ends with tool uses that have no results (the agent stopped
/// mid-dispatch), a tool message answering each is appended and journaled: with the result its
/// tool recovers from the journal ([`Tool::recover`](crate::Tool::recover)), or an
/// `unknown outcome` error result. Changed [`instructions`](crate::Agent::instructions) are then
/// applied with a context checkpoint, and the seed, if any, follows. Its lifetime turn counter is
/// restored independently of the number of messages retained in checkpoint context. It reads the
/// journal with `Journal::load_resume`, and runs under the runtime, whatever its lineage.
pub struct ResumeBuilder<'a> {
    harness: &'a Harness,
    id: AgentId,
    agent: Agent,
    seed: Vec<Arc<Message>>,
}

impl<'a> ResumeBuilder<'a> {
    pub(crate) fn new(harness: &'a Harness, id: AgentId, agent: Agent) -> Self {
        Self { harness, id, agent, seed: Vec::new() }
    }

    /// Append a user message built from `prompt` to the seed.
    pub fn prompt(mut self, p: impl Into<String>) -> Self {
        self.seed.push(Arc::new(Message::user(p)));
        self
    }

    /// Append `messages` to the seed.
    pub fn seed(mut self, messages: Vec<Arc<Message>>) -> Self {
        self.seed.extend(messages);
        self
    }

    /// Resume the agent. Returns the [`AgentHandle`] for it.
    ///
    /// Fails with [`Error::DuplicateAgent`] while the id is registered (the agent is still
    /// running or its inbox is reserved), with [`Error::NotJournaled`] when the journal holds
    /// nothing for it, and with [`Error::ShutDown`] once [`Harness::shutdown`] has been called.
    /// Also fails with [`Error::Journal`] when another runtime sharing the journal wrote to the
    /// agent, or the agent's records were removed, after this resume read it; the resume then
    /// journals only its `AgentSpawned` and an `AgentFinished` holding the error, and resuming
    /// again reads the newer records.
    pub async fn execute(self) -> Result<AgentHandle> {
        let Self { harness, id, agent, seed } = self;
        let shared = &harness.shared;
        // Claim the id before reading its journal, so nothing in this runtime appends to it
        // between the read and the claim. Another runtime sharing the journal is caught by
        // `check_unchanged` once the resume is journaled.
        let events = Some(Arc::downgrade(&shared.events));
        let reservation = InboxReservation::adopt(shared.router.clone(), id, events)?;
        let records = load_records(shared, id).await?;
        if records.is_empty() {
            return Err(Error::NotJournaled(id));
        }
        let parent = Parent::root(harness, first_lineage(&records));
        let resume = resume_context(&records, id)?;
        run_spawn(shared, agent, seed, Some(resume), parent, Some(reservation)).await
    }
}
