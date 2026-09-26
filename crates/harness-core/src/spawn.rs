//! Spawn builder and [`Spawner`] trait.
//!
//! `Harness::spawn(agent)` and `Cx::spawn(agent)` both return a
//! [`SpawnBuilder`]. The builder collects the seed (prompt, history, or
//! resume target) and optional inbox, then dispatches via the [`Spawner`]
//! trait at `execute()` time. `Harness` and `Cx` each implement `Spawner`;
//! the implementations differ in the parent, depth, and cancel token they give
//! the new agent.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::TryStreamExt;
use tokio_util::sync::CancellationToken;

use crate::content::Block;
use crate::content::Message;
use crate::content::Role;
use crate::content::Text;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::error::Error;
use crate::error::Result;
use crate::id::AgentId;
use crate::journal::Record;
use crate::journal::project;
use crate::mailbox::Mailbox;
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
/// then the terminal. They differ in the parent, depth, and cancel token the new agent gets.
pub trait Spawner: sealed::Sealed + Send + Sync {
    /// Run the spawn chain for `agent`.
    fn dispatch(
        &self,
        agent: Agent,
        seed: Vec<Arc<Message>>,
        inbox: Option<Mailbox>,
        resume_from: Option<AgentId>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>>;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for crate::runtime::Harness {}
    impl Sealed for crate::context::Cx {}
}

impl Spawner for Harness {
    fn dispatch(
        &self,
        agent: Agent,
        seed: Vec<Arc<Message>>,
        inbox: Option<Mailbox>,
        resume_from: Option<AgentId>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>> {
        Box::pin(async move {
            let mut resume = None;
            let inbox = match resume_from {
                None => inbox,
                Some(id) => {
                    if inbox.is_some() {
                        return Err(Error::InvalidSpawn(
                            "a resumed agent keeps its id and cannot adopt a mailbox".into(),
                        ));
                    }
                    // Claim the id before reading its journal, so no other writer can append to
                    // it between the read and the claim.
                    let mailbox = Mailbox::adopt(self.shared.router.clone(), id)?;
                    let history = load_history(&self.shared, id).await?;
                    let repair = interrupted_results(id, &history)?.map(Arc::new);
                    resume = Some(Resume { history, repair });
                    Some(mailbox)
                }
            };
            let parent = Parent { id: None, depth: 1, cancel: self.shared.cancel_root.clone() };
            run_spawn(&self.shared, agent, seed, resume, parent, inbox).await
        })
    }
}

impl Spawner for crate::context::Cx {
    fn dispatch(
        &self,
        agent: Agent,
        seed: Vec<Arc<Message>>,
        inbox: Option<Mailbox>,
        resume_from: Option<AgentId>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>> {
        Box::pin(async move {
            if resume_from.is_some() {
                return Err(Error::InvalidSpawn(
                    "resume_from is only supported on Harness; use Harness::spawn(agent).resume_from(id).execute()"
                        .into(),
                ));
            }
            let parent = Parent {
                id: Some(self.agent_id()),
                depth: self.depth() + 1,
                cancel: self.inner.cancel.clone(),
            };
            run_spawn(&self.inner.rt, agent, seed, None, parent, inbox).await
        })
    }
}

/// The journaled history of agent `id`. Fails if the journal holds no records for it.
async fn load_history(runtime: &RuntimeShared, id: AgentId) -> Result<Vec<Arc<Message>>> {
    let records: Vec<Record> =
        runtime.journal.load(id).try_collect().await.map_err(|e| match e {
            Error::Journal(_) => e,
            other => Error::Journal(other.to_string()),
        })?;
    if records.is_empty() {
        return Err(Error::Journal(format!("no journal records for agent {id}")));
    }
    Ok(project(records))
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

/// A resumed agent's journaled history, and the message answering tool uses it left unanswered.
struct Resume {
    history: Vec<Arc<Message>>,
    repair: Option<Arc<Message>>,
}

/// Where a new agent sits in the agent tree.
struct Parent {
    id: Option<AgentId>,
    depth: usize,
    cancel: CancellationToken,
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
    let (resumed, repair) = match resume {
        Some(Resume { history, repair }) => (Some(history), repair),
        None => (None, None),
    };
    let req = SpawnReq {
        agent,
        seed,
        resumed,
        repair,
        parent: parent.id,
        depth: parent.depth,
        live_agents,
        inbox,
        parent_cancel: parent.cancel,
        runtime: runtime.clone(),
        reservation,
        _running: running,
    };
    chain.run(req).await
}

/// Builder for a pending spawn. Constructed by
/// [`Harness::spawn`](crate::runtime::Harness::spawn) or
/// [`Cx::spawn`](crate::context::Cx::spawn). Configure with
/// [`prompt`](Self::prompt), [`history`](Self::history),
/// [`inbox`](Self::inbox), or [`resume_from`](Self::resume_from),
/// then call [`execute`](Self::execute) to dispatch.
pub struct SpawnBuilder<'a, S: Spawner + ?Sized> {
    spawner: &'a S,
    agent: Agent,
    seed: Seed,
    inbox: Option<Mailbox>,
}

/// Where the seed for a spawned agent comes from. `Prompt` and
/// `History` are caller-supplied; `Resume` instructs the `Spawner`
/// (only `Harness` supports it) to continue the given agent from its
/// journal. The variants are mutually exclusive — calling any of the setters
/// replaces the previous choice, so combining them is impossible
/// by construction.
enum Seed {
    Empty,
    Prompt(String),
    History(Vec<Arc<Message>>),
    Resume(AgentId),
}

impl<'a, S: Spawner + ?Sized> SpawnBuilder<'a, S> {
    pub(crate) fn new(spawner: &'a S, agent: Agent) -> Self {
        Self { spawner, agent, seed: Seed::Empty, inbox: None }
    }

    /// Set the seed to a single user message built from `prompt`.
    /// Replaces any previous seed.
    pub fn prompt(mut self, p: impl Into<String>) -> Self {
        self.seed = Seed::Prompt(p.into());
        self
    }

    /// Set the seed to an explicit message history. Useful for
    /// callers that want to inject system or developer messages
    /// before the user prompt. Replaces any previous seed.
    pub fn history(mut self, h: Vec<Arc<Message>>) -> Self {
        self.seed = Seed::History(h);
        self
    }

    /// Spawn the agent into a mailbox reserved with
    /// [`Harness::mailbox`](crate::Harness::mailbox) or [`Cx::mailbox`](crate::Cx::mailbox).
    /// The agent takes the mailbox's id, so addresses handed out before the spawn reach it.
    pub fn inbox(mut self, m: Mailbox) -> Self {
        self.inbox = Some(m);
        self
    }

    /// Continue agent `id`: the spawned agent takes id `id` and starts from the history
    /// projected from its journal records, which are not journaled again. If that history ends
    /// with tool uses that have no results (the agent stopped mid-dispatch), a tool message
    /// answering each with an `interrupted` error result is appended and journaled. The agent's
    /// turn counter continues from the number of assistant messages in that history.
    ///
    /// Fails with [`Error::DuplicateAgent`] while `id` is registered (the agent is still running
    /// or its mailbox is reserved) and with [`Error::Journal`] when the journal holds nothing for
    /// `id`. Only valid on `Harness::spawn`. Replaces any previous seed.
    pub fn resume_from(mut self, id: AgentId) -> Self {
        self.seed = Seed::Resume(id);
        self
    }

    /// Dispatch the spawn. Returns the [`AgentHandle`] for the new agent. Fails with
    /// [`Error::ShutDown`] once [`Harness::shutdown`] has been called.
    pub async fn execute(self) -> Result<AgentHandle> {
        let (seed, resume_from) = match self.seed {
            Seed::Empty => {
                return Err(Error::InvalidSpawn(
                    "spawn requires prompt(), history(), or resume_from()".into(),
                ));
            }
            Seed::Prompt(p) => (vec![Arc::new(Message::user(p))], None),
            Seed::History(h) => (h, None),
            Seed::Resume(id) => (Vec::new(), Some(id)),
        };
        self.spawner.dispatch(self.agent, seed, self.inbox, resume_from).await
    }
}
