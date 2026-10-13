//! Spawn builder and [`Spawner`] trait.
//!
//! `Harness::spawn(agent)` and `Cx::spawn(agent)` both return a
//! [`SpawnBuilder`]. The builder collects the seed (a prompt or messages), the agent to resume,
//! and an optional inbox, then dispatches via the [`Spawner`] trait at `execute()` time.
//! `Harness` and `Cx` each implement `Spawner`; the implementations differ in
//! the lineage and cancel token they give the new agent.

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
use crate::event::AgentSpawned;
use crate::id::AgentId;
use crate::journal::Record;
use crate::journal::Replay;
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
    resume: Option<AgentId>,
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
        let PendingSpawn { agent, seed, inbox, resume, lifetime: _ } = spawn;
        Box::pin(async move {
            let (resume, inbox, lineage) = match resume {
                None => (None, inbox, Lineage::root()),
                Some(id) => {
                    if inbox.is_some() {
                        return Err(Error::InvalidSpawn(
                            "a resumed agent keeps its id and cannot adopt a mailbox".into(),
                        ));
                    }
                    // Claim the id before reading its journal, so nothing in this runtime appends
                    // to it between the read and the claim. Another runtime sharing the journal
                    // is caught by `check_unchanged` once the resume is journaled.
                    let events = Some(Arc::downgrade(&self.shared.events));
                    let mailbox = Mailbox::adopt(self.shared.router.clone(), id, events)?;
                    let records = load_records(&self.shared, id).await?;
                    if records.is_empty() {
                        return Err(Error::Journal(format!("no journal records for agent {id}")));
                    }
                    let lineage = first_lineage(&records);
                    let resume = resume_context(&records, id)?;
                    (Some(resume), Some(mailbox), lineage)
                }
            };
            let parent = Parent {
                lineage,
                scope: self.shared.root.clone(),
                scopes: Vec::new(),
                tool_use: None,
            };
            run_spawn(&self.shared, agent, seed, resume, parent, inbox).await
        })
    }
}

impl Spawner for crate::context::Cx {
    fn dispatch(
        &self,
        spawn: PendingSpawn,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>> {
        let PendingSpawn { agent, seed, inbox, resume: _, lifetime } = spawn;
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
                        return Err(if cancel.cancelled_on_purpose() {
                            Error::Cancelled
                        } else {
                            Error::ShutDown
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
        .find_map(|r| {
            if let Some(checkpoint) = r.event.as_any().downcast_ref::<crate::ContextCheckpoint>() {
                Some(checkpoint.lineage.clone())
            } else {
                r.event.as_any().downcast_ref::<AgentSpawned>().map(|s| s.lineage.clone())
            }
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
        (Some(only), None) if only.event.as_any().is::<AgentSpawned>() => Ok(()),
        (None, _) => Err(Error::Journal(format!(
            "agent {agent}: the journal did not return the resume's AgentSpawned after appending it"
        ))),
        _ => Err(Error::Journal(format!(
            "agent {agent} was written to by another runtime while it was being resumed; resume \
             it again"
        ))),
    }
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
/// [`resume_from`](Self::resume_from), or [`detached`](Self::detached), then call
/// [`execute`](Self::execute) to dispatch.
///
/// The seed starts the agent's history, after the agent's
/// [`instructions`](crate::Agent::instructions), and is journaled with its `AgentSpawned`. It may
/// be empty, as for an agent that waits for deliveries.
pub struct SpawnBuilder<'a, S: Spawner + ?Sized> {
    spawner: &'a S,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    resume: Option<AgentId>,
    inbox: Option<&'a Mailbox>,
    lifetime: Lifetime,
}

impl<'a, S: Spawner + ?Sized> SpawnBuilder<'a, S> {
    pub(crate) fn new(spawner: &'a S, agent: Agent) -> Self {
        Self {
            spawner,
            agent,
            seed: Vec::new(),
            resume: None,
            inbox: None,
            lifetime: Lifetime::Call,
        }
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
    /// The agent takes the mailbox's id, so sends to that id made before the spawn reach it. A
    /// spawn that fails before the agent takes the mailbox leaves it reserved for a retry; one
    /// into a mailbox an agent already took fails with [`Error::InvalidSpawn`]. See [`Mailbox`].
    pub fn inbox(mut self, m: &'a Mailbox) -> Self {
        self.inbox = Some(m);
        self
    }
}

impl<'a> SpawnBuilder<'a, Harness> {
    /// Continue agent `id`: the spawned agent takes id `id` and the lineage of its first
    /// `AgentSpawned`, and starts from its [`history`](crate::history) in the journal, which is
    /// not journaled again. If that history ends
    /// with tool uses that have no results (the agent stopped mid-dispatch), a tool message
    /// answering each with an `interrupted` error result is appended and journaled. The seed, if
    /// any, follows, so a resumed agent can be given new input. The agent's
    /// [`instructions`](crate::Agent::instructions) are not applied again: it keeps the ones
    /// journaled when it was first spawned. Its lifetime turn counter is restored independently
    /// of the number of messages retained in checkpoint context. It reads the journal with
    /// `Journal::load_resume`, which an indexed backend answers without reading records a
    /// checkpoint covers.
    ///
    /// Fails with [`Error::DuplicateAgent`] while `id` is registered (the agent is still running
    /// or its mailbox is reserved) and with [`Error::Journal`] when the journal holds nothing for
    /// `id`, and with [`Error::InvalidSpawn`] when combined with [`inbox`](Self::inbox). Also
    /// fails with [`Error::Journal`] when another runtime sharing the journal wrote to the agent
    /// after this resume read it; the resume then journals only its `AgentSpawned` and an
    /// `AgentFinished` holding the error, and resuming again reads the newer records.
    pub fn resume_from(mut self, id: AgentId) -> Self {
        self.resume = Some(id);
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
        let Self { spawner, agent, seed, resume, inbox, lifetime } = self;
        let inbox = inbox.map(Mailbox::share);
        spawner.dispatch(PendingSpawn { agent, seed, inbox, resume, lifetime }).await
    }
}
