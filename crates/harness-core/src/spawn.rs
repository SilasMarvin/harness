//! Spawn builder and [`Spawner`] trait.
//!
//! `Harness::spawn(agent)` and `Cx::spawn(agent)` both return a
//! [`SpawnBuilder`]. The builder collects the seed (a prompt or messages) and an optional inbox,
//! then dispatches via the [`Spawner`] trait at `execute()` time. `Harness` and `Cx` each
//! implement `Spawner`; the implementations differ in the lineage and cancel token they give the
//! new agent. `Harness::resume(id, agent)` returns a [`ResumeBuilder`], which continues an agent
//! from its journal.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::TryStreamExt;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::cancel::CancelScope;
use crate::content::Block;
use crate::content::Message;
use crate::content::Role;
use crate::content::Text;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::Event;
use crate::id::AgentId;
use crate::journal::Record;
use crate::journal::Replay;
use crate::journal::is_open;
use crate::journal::replay;
use crate::lineage::Lineage;
use crate::mailbox::Mailbox;
use crate::middleware::LastReply;
use crate::middleware::SpawnReq;
use crate::middleware::compose;
use crate::runtime::Agent;
use crate::runtime::AgentHandle;
use crate::runtime::Harness;
use crate::runtime::RuntimeShared;
use crate::runtime::Writer;
use crate::session::INTERRUPTED;

/// Something agents can be spawned from: [`Harness`] for root agents and
/// [`Cx`](crate::Cx) for sub-agents. Sealed; [`SpawnBuilder::execute`] calls it.
///
/// Both run the same chain: runtime spawn middleware, then the child agent's spawn middleware,
/// then the terminal. They differ in the lineage and cancel token the new agent gets.
pub trait Spawner: sealed::Sealed + Send + Sync {
    /// Run the spawn chain for `spawn`.
    fn dispatch(
        &self,
        spawn: PendingSpawn,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>>;
}

/// A spawn a [`SpawnBuilder`] has configured, handed to its [`Spawner`]. Only core builds one, so
/// `SpawnBuilder::execute` is the only way to spawn.
pub struct PendingSpawn {
    agent: Agent,
    seed: Vec<Arc<Message>>,
    inbox: Option<Mailbox>,
    lifetime: Lifetime,
}

/// What a sub-agent spawned through a `Cx` runs under, and so what ends it.
#[derive(Clone, Copy)]
enum Lifetime {
    /// The call the `Cx` was handed to, or the agent for the agent's own `Cx`.
    Call,
    /// The spawning agent.
    Agent,
    /// The runtime.
    Detached,
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for crate::runtime::Harness {}
    impl Sealed for crate::context::Cx {}
}

impl Spawner for Harness {
    fn dispatch(
        &self,
        spawn: PendingSpawn,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>> {
        let PendingSpawn { agent, seed, inbox, lifetime: _ } = spawn;
        Box::pin(async move {
            let parent = Parent::root(self, Lineage::root());
            run_spawn(&self.shared, agent, seed, None, parent, inbox).await
        })
    }
}

impl Spawner for crate::context::Cx {
    fn dispatch(
        &self,
        spawn: PendingSpawn,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>> {
        let PendingSpawn { agent, seed, inbox, lifetime } = spawn;
        Box::pin(async move {
            let scope = match lifetime {
                Lifetime::Detached => None,
                Lifetime::Agent => Some(&self.inner.children),
                Lifetime::Call => Some(self.spawn_scope()),
            };
            let (scope, scopes) = match scope {
                None => (self.inner.rt.root.clone(), Vec::new()),
                Some(scope) => {
                    let cancel = scope.cancel_scope();
                    let Some(tokens) = scope.admit() else {
                        // Closed on purpose, as when its call ended, unless only the shutdown
                        // closed it.
                        return Err(match cancel.cause() {
                            Some(_) => Error::Cancelled,
                            None => Error::ShutDown,
                        });
                    };
                    (cancel.clone(), tokens)
                }
            };
            let tool_use = self.tool_use_id().map(str::to_string);
            let parent = Parent { lineage: self.child_lineage(), scope, scopes, tool_use };
            run_spawn(&self.inner.rt, agent, seed, None, parent, inbox).await
        })
    }
}

/// The error an abandoned agent's `AgentFinished` holds.
const ABANDONED: &str = "abandoned: closed out without running after its process stopped";

/// See [`Harness::abandon`].
pub(crate) async fn abandon(runtime: &RuntimeShared, id: AgentId) -> Result<()> {
    let _running = runtime.tasks.token();
    if runtime.tasks.is_closed() {
        return Err(Error::ShutDown);
    }
    // Held until the `AgentFinished` is journaled, so nothing in this runtime resumes the agent
    // meanwhile.
    let events = Some(Arc::downgrade(&runtime.events));
    let _claim = Mailbox::adopt(runtime.router.clone(), id, events)?;
    let records = load_records(runtime, id).await?;
    if records.is_empty() {
        return Err(Error::UnknownAgent(id));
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
        .unwrap_or_default()
}

/// The history, latest reply, turn count and repair to resume from.
fn resume_context(records: &[Record], agent: AgentId) -> Result<Resume> {
    let Replay { history, last_reply, turn } = replay(records, Some(agent))?;
    let repair = interrupted_results(agent, &history)?.map(Arc::new);
    let through = records.iter().map(|r| r.seq).max().unwrap_or(0);
    Ok(Resume { history, repair, last_reply, turn, through })
}

/// Fails if `agent`'s journal holds anything after record `through`, the last one a resume read,
/// but the `AgentSpawned` the resume has just journaled: another runtime wrote to the agent
/// between the resume's read and its `AgentSpawned`, so the history it read is stale.
pub(crate) async fn check_unchanged(
    runtime: &RuntimeShared,
    agent: AgentId,
    through: u64,
) -> Result<()> {
    let records = load_records(runtime, agent).await?;
    let mut later = records.iter().filter(|r| r.seq > through);
    match (later.next(), later.next()) {
        (Some(only), None) if matches!(*only.event, Event::AgentSpawned(_)) => Ok(()),
        (None, _) => Err(Error::Journal(format!(
            "agent {agent}: the journal did not return the resume's AgentSpawned after appending it"
        ))),
        _ => Err(Error::Journal(format!(
            "agent {agent} was written to by another runtime while it was being resumed; resume \
             it again"
        ))),
    }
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

/// A tool message answering, with an `interrupted` error result, each tool use at the end of
/// `history` that no tool result answers, as when the agent stopped mid-dispatch. `None` when every
/// tool use is answered. Fails when an unanswered tool use is followed by anything but tool
/// messages, because results appended after that cannot directly follow their tool use.
fn interrupted_results(agent: AgentId, history: &[Arc<Message>]) -> Result<Option<Message>> {
    let mut pending: Vec<String> = Vec::new();
    for (i, message) in history.iter().enumerate() {
        if !pending.is_empty() && message.role != Role::Tool {
            return Err(Error::Journal(format!(
                "agent {agent}: tool uses {pending:?} are unanswered before message {i}; resuming \
                 cannot place results for them"
            )));
        }
        for block in &message.content {
            let any = block.as_any();
            if let Some(tool_use) = any.downcast_ref::<ToolUse>() {
                pending.push(tool_use.id.clone());
            } else if let Some(result) = any.downcast_ref::<ToolResult>() {
                pending.retain(|id| *id != result.id);
            }
        }
    }
    if pending.is_empty() {
        return Ok(None);
    }
    let results = pending
        .into_iter()
        .map(|id| {
            let text: Box<dyn Block> = Box::new(Text { text: INTERRUPTED.into() });
            ToolResult { id, content: vec![text], is_error: true }
        })
        .collect();
    Ok(Some(Message::tool_results(results)))
}

/// A resumed agent's journaled history, the message answering tool uses it left unanswered, its
/// latest reply, and its turn count.
struct Resume {
    history: Vec<Arc<Message>>,
    repair: Option<Arc<Message>>,
    last_reply: Option<LastReply>,
    turn: u32,
    /// The sequence of the last record read.
    through: u64,
}

/// Where a new agent sits in the agent tree: its lineage, the scope its own is a child of, its
/// admission to the spawn scopes that wait for it, and the parent's tool use that spawned it.
struct Parent {
    lineage: Lineage,
    scope: CancelScope,
    scopes: Vec<TaskTrackerToken>,
    tool_use: Option<String>,
}

impl Parent {
    /// A place under `harness`'s runtime, with `lineage`.
    fn root(harness: &Harness, lineage: Lineage) -> Self {
        Self { lineage, scope: harness.shared.root.clone(), scopes: Vec::new(), tool_use: None }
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
    inbox: Option<Mailbox>,
) -> Result<AgentHandle> {
    // Holding a tracker token keeps `shutdown` waiting for this spawn; the terminal checks again
    // for a shutdown that began after this check.
    let running = runtime.tasks.token();
    if runtime.tasks.is_closed() {
        return Err(Error::ShutDown);
    }
    let chain = compose(&runtime.spawn_mw, &agent.spawn_mw, runtime.spawn_terminal.clone());
    let (reservation, live_agents) = runtime.reserve_live();
    let (resumed, repair, last_reply, resumed_turn, resumed_through) = match resume {
        Some(Resume { history, repair, last_reply, turn, through }) => {
            (Some(history), repair, last_reply, Some(turn), Some(through))
        }
        None => (None, None, None, None, None),
    };
    let req = SpawnReq {
        agent,
        seed,
        resumed,
        repair,
        last_reply,
        resumed_turn,
        resumed_through,
        lineage: parent.lineage,
        tool_use: parent.tool_use,
        live_agents,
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
/// [`Harness::spawn`](crate::runtime::Harness::spawn) or
/// [`Cx::spawn`](crate::context::Cx::spawn). Optionally build the seed with
/// [`prompt`](Self::prompt) and [`seed`](Self::seed), and set [`inbox`](Self::inbox),
/// [`detached`](Self::detached), or [`outlive_call`](Self::outlive_call), then call
/// [`execute`](Self::execute) to dispatch.
///
/// The seed starts the agent's history, after the agent's
/// [`instructions`](crate::Agent::instructions), and is journaled with its `AgentSpawned`. It may
/// be empty, as for an agent that waits for deliveries.
pub struct SpawnBuilder<'a, S: Spawner + ?Sized> {
    spawner: &'a S,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    inbox: Option<&'a Mailbox>,
    lifetime: Lifetime,
}

impl<'a, S: Spawner + ?Sized> SpawnBuilder<'a, S> {
    pub(crate) fn new(spawner: &'a S, agent: Agent) -> Self {
        Self { spawner, agent, seed: Vec::new(), inbox: None, lifetime: Lifetime::Call }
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

    /// Spawn the agent into a mailbox reserved with [`Harness::mailbox`](crate::Harness::mailbox)
    /// or [`Cx::mailbox`](crate::Cx::mailbox).
    /// The agent takes the mailbox's id, so sends to that id made before the spawn reach it. See
    /// [`Mailbox`] for what a failed spawn leaves and when a spawn into it fails.
    pub fn inbox(mut self, m: &'a Mailbox) -> Self {
        self.inbox = Some(m);
        self
    }
}

impl<'a> SpawnBuilder<'a, crate::context::Cx> {
    /// Run the sub-agent under the runtime rather than under the agent spawning it, as a resumed
    /// agent runs: it keeps its place in the tree (its lineage names its parent) but outlives the
    /// call that spawned it and the parent, and only its own cancel or shutdown stops it. For work
    /// a tool starts in the background.
    pub fn detached(mut self) -> Self {
        self.lifetime = Lifetime::Detached;
        self
    }

    /// Run the sub-agent under the agent spawning it rather than under the call this `Cx` was
    /// handed to: it outlives the call, and the agent cancels it and waits for it when it
    /// finishes. For a tool that starts a helper the agent keeps working with.
    pub fn outlive_call(mut self) -> Self {
        self.lifetime = Lifetime::Agent;
        self
    }
}

impl<'a, S: Spawner + ?Sized> SpawnBuilder<'a, S> {
    /// Dispatch the spawn. Returns the [`AgentHandle`] for the new agent. Fails with
    /// [`Error::ShutDown`] once [`Harness::shutdown`] has been called.
    pub async fn execute(self) -> Result<AgentHandle> {
        let Self { spawner, agent, seed, inbox, lifetime } = self;
        let inbox = inbox.map(Mailbox::share);
        spawner.dispatch(PendingSpawn { agent, seed, inbox, lifetime }).await
    }
}

/// Builder for continuing an agent from its journal. Constructed by
/// [`Harness::resume`](crate::Harness::resume). Optionally give the agent new input with
/// [`prompt`](Self::prompt) and [`seed`](Self::seed), then call [`execute`](Self::execute).
///
/// The resumed agent takes the id it is resumed from and the lineage of its first
/// `AgentSpawned`, and starts from its [`history`](crate::history) in the journal, which is not
/// journaled again. If that history ends with tool uses that have no results (the agent stopped
/// mid-dispatch), a tool message answering each with an `interrupted` error result is appended
/// and journaled. Changed [`instructions`](crate::Agent::instructions) are then applied with a
/// context checkpoint, and the seed, if any, follows. Its lifetime turn counter is restored
/// independently of the number of messages retained in checkpoint context. It reads the journal
/// with `Journal::load_resume`, and runs under the runtime, whatever its lineage.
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
    /// running or its mailbox is reserved), with [`Error::UnknownAgent`] when the journal holds
    /// nothing for it, and with [`Error::ShutDown`] once [`Harness::shutdown`] has been called.
    /// Also fails with [`Error::Journal`] when another runtime sharing the journal wrote to the
    /// agent after this resume read it; the resume then journals only its `AgentSpawned` and an
    /// `AgentFinished` holding the error, and resuming again reads the newer records.
    pub async fn execute(self) -> Result<AgentHandle> {
        let Self { harness, id, agent, seed } = self;
        let shared = &harness.shared;
        // Claim the id before reading its journal, so nothing in this runtime appends to it
        // between the read and the claim. Another runtime sharing the journal is caught by
        // `check_unchanged` once the resume is journaled.
        let events = Some(Arc::downgrade(&shared.events));
        let mailbox = Mailbox::adopt(shared.router.clone(), id, events)?;
        let records = load_records(shared, id).await?;
        if records.is_empty() {
            return Err(Error::UnknownAgent(id));
        }
        let parent = Parent::root(harness, first_lineage(&records));
        let resume = resume_context(&records, id)?;
        run_spawn(shared, agent, seed, Some(resume), parent, Some(mailbox)).await
    }
}
