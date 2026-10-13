//! Spawn builder and [`Spawner`] trait.
//!
//! `Harness::spawn(agent)` and `Cx::spawn(agent)` both return a
//! [`SpawnBuilder`]. The builder collects the seed (a prompt or history), the agent to resume,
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
use crate::event::MessageAppended;
use crate::id::AgentId;
use crate::journal::Record;
use crate::lineage::Lineage;
use crate::mailbox::Mailbox;
use crate::middleware::LastReply;
use crate::middleware::Outcome;
use crate::middleware::SpawnReq;
use crate::middleware::compose;
use crate::runtime::Agent;
use crate::runtime::AgentHandle;
use crate::runtime::Harness;
use crate::runtime::RuntimeShared;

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
                    // Claim the id before reading its journal, so no other writer can append to
                    // it between the read and the claim.
                    let mailbox = Mailbox::adopt(self.shared.router.clone(), id)?;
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

/// The history, latest reply, turn count and repair to resume from. Only model context: custom
/// policy events remain available through `Journal::load`. A restored reply does not measure the
/// history, since nothing records what request produced it.
fn resume_context(records: &[Record], agent: AgentId) -> Result<Resume> {
    let mut history = Vec::new();
    let mut last_reply = None;
    let mut turn = 0_u32;
    for record in records {
        if let Some(appended) = record.event.as_any().downcast_ref::<MessageAppended>() {
            if appended.agent != agent {
                return Err(Error::Journal("foreign message in agent journal".into()));
            }
            if appended.message.role == Role::Assistant {
                turn = turn
                    .checked_add(1)
                    .ok_or_else(|| Error::Journal("turn counter exhausted".into()))?;
            }
            history.push(appended.message.clone());
            if let Some(stop) = &appended.stop {
                last_reply = Some(restored_reply(
                    appended.message.clone(),
                    stop.clone(),
                    appended.usage.unwrap_or_default(),
                ));
            }
        } else if let Some(checkpoint) =
            record.event.as_any().downcast_ref::<crate::ContextCheckpoint>()
        {
            if checkpoint.version != 1 {
                return Err(Error::Journal(format!(
                    "unsupported context checkpoint version {}",
                    checkpoint.version
                )));
            }
            let retained_turns =
                checkpoint.messages.iter().filter(|m| m.role == Role::Assistant).count();
            if checkpoint.agent != agent || (checkpoint.turn as usize) < retained_turns {
                return Err(Error::Journal("invalid context checkpoint metadata".into()));
            }
            crate::checkpoint::validate(
                &checkpoint.messages,
                &checkpoint.messages,
                checkpoint.last_stop.as_ref(),
            )
            .map_err(journal_error)?;
            turn = checkpoint.turn;
            last_reply = checkpoint.last_stop.clone().map(|stop| {
                let message = checkpoint.messages.last().expect("validated non-empty").clone();
                restored_reply(message, stop, checkpoint.last_usage.unwrap_or_default())
            });
            history = checkpoint.messages.clone();
        }
    }
    let repair = interrupted_results(agent, &history)?.map(Arc::new);
    Ok(Resume { history, repair, last_reply, turn })
}

fn restored_reply(
    message: Arc<Message>,
    stop: crate::StopReason,
    usage: crate::Usage,
) -> LastReply {
    LastReply { outcome: Outcome { message, stop, usage }, measures_context: false }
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
            let text: Box<dyn Block> = Box::new(Text { text: "interrupted".into() });
            Box::new(ToolResult { id, content: vec![text], is_error: true }) as Box<dyn Block>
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
    let (resumed, repair, last_reply, resumed_turn) = match resume {
        Some(Resume { history, repair, last_reply, turn }) => {
            (Some(history), repair, last_reply, Some(turn))
        }
        None => (None, None, None, None),
    };
    let req = SpawnReq {
        agent,
        seed,
        resumed,
        repair,
        last_reply,
        resumed_turn,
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
/// [`prompt`](Self::prompt) and [`history`](Self::history), and set [`inbox`](Self::inbox),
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

    /// Append `h` to the seed.
    pub fn history(mut self, h: Vec<Arc<Message>>) -> Self {
        self.seed.extend(h);
        self
    }

    /// Spawn the agent into a mailbox reserved with [`Harness::mailbox`](crate::Harness::mailbox)
    /// or [`Cx::mailbox`](crate::Cx::mailbox).
    /// The agent takes the mailbox's id, so addresses handed out before the spawn reach it. A
    /// spawn that fails before the agent takes the mailbox leaves it reserved for a retry; one
    /// into a mailbox an agent already took fails with [`Error::InvalidSpawn`]. See [`Mailbox`].
    pub fn inbox(mut self, m: &'a Mailbox) -> Self {
        self.inbox = Some(m);
        self
    }
}

impl<'a> SpawnBuilder<'a, Harness> {
    /// Continue agent `id`: the spawned agent takes id `id` and the lineage of its first
    /// `AgentSpawned`, and starts from the history projected from its journal records, which are
    /// not journaled again. If that history ends
    /// with tool uses that have no results (the agent stopped mid-dispatch), a tool message
    /// answering each with an `interrupted` error result is appended and journaled. The seed, if
    /// any, follows, so a resumed agent can be given new input. The agent's
    /// [`instructions`](crate::Agent::instructions) are not applied again: it keeps the ones
    /// journaled when it was first spawned. Its lifetime turn counter is restored independently
    /// of the number of messages retained in checkpoint context. Uses `Journal::load_resume`;
    /// indexed backends can skip records covered by a checkpoint. Policy state uses full `load`.
    ///
    /// Fails with [`Error::DuplicateAgent`] while `id` is registered (the agent is still running
    /// or its mailbox is reserved) and with [`Error::Journal`] when the journal holds nothing for
    /// `id`, and with [`Error::InvalidSpawn`] when combined with [`inbox`](Self::inbox).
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
