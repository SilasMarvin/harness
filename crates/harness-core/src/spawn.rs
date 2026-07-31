//! Spawn builder and [`Spawner`] trait.
//!
//! `Harness::spawn(agent, seed)` and `Cx::spawn(agent, seed)` both
//! return a [`Spawn`] builder. The seed is a [`Seed`] enum selecting
//! between a single user prompt, an explicit message history, or a
//! journal resume target; it is required at the entry point. The
//! only optional chain is [`Spawn::inbox`], for caller-supplied
//! mailboxes. Dispatch happens at [`Spawn::execute`]. `Harness` and
//! `Cx` each implement `Spawner`; the implementations differ in how
//! they fill in the `SpawnReq` (parent, depth, parent cancel token,
//! runtime) before running the chain.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures::StreamExt;

use crate::content::Message;
use crate::error::Error;
use crate::error::Result;
use crate::event::MessageAppended;
use crate::id::AgentId;
use crate::mailbox::Mailbox;
use crate::middleware::SpawnReq;
use crate::runtime::Agent;
use crate::runtime::AgentHandle;
use crate::runtime::Harness;

/// A `Spawner` can dispatch a `SpawnReq` to produce an `AgentHandle`.
/// `Harness` and `Cx` both implement `Spawner`. The implementations
/// differ only in how the `SpawnReq` is filled in:
///
/// - `Harness` writes `parent: None`, `depth: 1`, `parent_cancel: cancel_root`.
/// - `Cx` writes `parent: Some(self.agent_id())`, `depth: self.depth() + 1`, `parent_cancel:
///   self.cancel`.
///
/// Both build the same chain (runtime spawn middleware + child agent's
/// per-agent spawn middleware + terminal) and call it with a plumbing
/// `Cx` (for `Harness`) or the real parent `Cx` (for `Cx`).
pub trait Spawner: Send + Sync {
    fn dispatch(
        &self,
        agent: Agent,
        seed: Vec<Arc<Message>>,
        inbox: Option<Mailbox>,
        resume_from: Option<AgentId>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>>;
}

impl Spawner for Harness {
    fn dispatch(
        &self,
        agent: Agent,
        mut seed: Vec<Arc<Message>>,
        inbox: Option<Mailbox>,
        resume_from: Option<AgentId>,
    ) -> Pin<Box<dyn Future<Output = Result<AgentHandle>> + Send + '_>> {
        Box::pin(async move {
            // Resume: load the journal, project MessageAppended into
            // history, and use that as the seed.
            if let Some(id) = resume_from {
                let journal = self.shared.journal.as_ref().ok_or_else(|| {
                    Error::Journal(
                        "resume requires a journal installed via HarnessBuilder::journal(...)"
                            .into(),
                    )
                })?;
                let mut history: Vec<Arc<Message>> = Vec::new();
                let mut stream = journal.load(id);
                while let Some(rec) = stream.next().await {
                    let rec = rec?;
                    if let Some(ma) = rec.event.as_any().downcast_ref::<MessageAppended>() {
                        history.push(ma.message.clone());
                    }
                }
                seed = history;
            }

            let live_agents = self.shared.live_agents.load(std::sync::atomic::Ordering::SeqCst);
            let req = SpawnReq {
                agent,
                seed,
                labels: Default::default(),
                parent: None,
                depth: 1,
                live_agents,
                parent_cancel: self.shared.cancel_root.as_inner().clone(),
                runtime: self.shared.clone(),
                inbox,
            };
            let runtime_mw = self.shared.spawn_mw.clone();
            let agent_mw = req.agent.spawn_mw.clone();
            let next = crate::middleware::boundary::chained::<crate::middleware::Spawn>(
                runtime_mw,
                agent_mw,
                self.shared.spawn_terminal.clone(),
            );
            next.run(req).await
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
                return Err(Error::Provider(
                    "Seed::Resume is only supported on Harness::spawn; use Harness::spawn(agent, Seed::Resume(id)).execute()"
                        .into(),
                ));
            }
            let live_agents = self.inner.rt.live_agents.load(std::sync::atomic::Ordering::SeqCst);
            let req = SpawnReq {
                agent,
                seed,
                labels: Default::default(),
                parent: Some(self.agent_id()),
                depth: self.depth() + 1,
                live_agents,
                parent_cancel: self.inner.cancel.as_inner().clone(),
                runtime: self.inner.rt.clone(),
                inbox,
            };
            let runtime_mw = self.inner.rt.spawn_mw.clone();
            let agent_mw = req.agent.spawn_mw.clone();
            let next = crate::middleware::boundary::chained::<crate::middleware::Spawn>(
                runtime_mw,
                agent_mw,
                self.inner.rt.spawn_terminal.clone(),
            );
            next.run(req).await
        })
    }
}

/// Source of the seed messages for a spawned agent. The variants are
/// mutually exclusive by construction: the builder takes the seed at
/// the entry point (`Harness::spawn` or `Cx::spawn`), so combining
/// them at one call site is a type error.
#[non_exhaustive]
pub enum Seed {
    /// A single user-role message built from the supplied text. The
    /// `String` becomes the only entry of the agent's seed history.
    Prompt(String),
    /// An explicit seed history. Useful for callers that want to
    /// inject system or developer messages before the first user
    /// turn. Pass `Vec::new()` to spawn an agent with no seed
    /// messages.
    History(Vec<Arc<Message>>),
    /// Replay the journal for the given [`AgentId`] and use the
    /// projected `MessageAppended` events as the seed. Only valid
    /// on `Harness::spawn`; `Cx::spawn` returns an error for this
    /// variant. Requires a `Journal` installed via
    /// `HarnessBuilder::journal(...)`.
    Resume(AgentId),
}

/// Builder for a pending spawn. Constructed by
/// [`Harness::spawn`](crate::runtime::Harness::spawn) or
/// [`Cx::spawn`](crate::context::Cx::spawn). The seed is fixed at
/// construction; the only optional chain is [`Spawn::inbox`], then
/// [`Spawn::execute`] dispatches.
pub struct Spawn<'a, S: Spawner + ?Sized> {
    spawner: &'a S,
    agent: Agent,
    seed: Seed,
    inbox: Option<Mailbox>,
}

impl<'a, S: Spawner + ?Sized> Spawn<'a, S> {
    pub(crate) fn new(spawner: &'a S, agent: Agent, seed: Seed) -> Self {
        Self { spawner, agent, seed, inbox: None }
    }

    /// Attach a caller-supplied [`Mailbox`]. The bundled
    /// [`Address`](crate::mailbox::Address) becomes the agent's
    /// external address; the inbox feeds the session. Lets
    /// multi-agent orchestrators wire shared mailboxes between
    /// agents.
    pub fn inbox(mut self, m: Mailbox) -> Self {
        self.inbox = Some(m);
        self
    }

    /// Dispatch the spawn. Returns the [`AgentHandle`] for the
    /// new agent.
    pub async fn execute(self) -> Result<AgentHandle> {
        let (seed, resume_from) = match self.seed {
            Seed::Prompt(p) => (vec![Arc::new(Message::user(p))], None),
            Seed::History(h) => (h, None),
            Seed::Resume(id) => (Vec::new(), Some(id)),
        };
        self.spawner.dispatch(self.agent, seed, self.inbox, resume_from).await
    }
}
