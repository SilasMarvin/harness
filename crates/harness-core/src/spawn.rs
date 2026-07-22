//! Spawn builder and [`Spawner`] trait.
//!
//! `Harness::spawn(agent)` and `Cx::spawn(agent)` both return a
//! [`Spawn`] builder. The builder collects the seed (prompt,
//! history, or resume target) and optional inbox, then dispatches
//! via the [`Spawner`] trait at `execute()` time. `Harness` and
//! `Cx` each implement `Spawner`; the implementations differ in
//! how they fill in the `SpawnReq` (parent, depth, parent cancel
//! token, runtime) before running the chain.
//!
//! Collapses the seven `spawn` / `spawn_with_*` / `resume` methods
//! that used to live on `Harness` and `Cx` into one builder with
//! three setters and one execute.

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
            // history, and use that as the seed. Replaces the old
            // `Harness::resume` direct path; the builder is the only
            // spawn entry point now.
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
                    "resume_from is only supported on Harness; use Harness::spawn(agent).resume_from(id).execute()"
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

/// Builder for a pending spawn. Constructed by
/// [`Harness::spawn`](crate::runtime::Harness::spawn) or
/// [`Cx::spawn`](crate::context::Cx::spawn). Configure with
/// [`prompt`](Self::prompt), [`history`](Self::history),
/// [`inbox`](Self::inbox), or [`resume_from`](Self::resume_from),
/// then call [`execute`](Self::execute) to dispatch.
pub struct Spawn<'a, S: Spawner + ?Sized> {
    spawner: &'a S,
    agent: Agent,
    seed: Seed,
    inbox: Option<Mailbox>,
}

/// Where the seed for a spawned agent comes from. `Prompt` and
/// `History` are caller-supplied; `Resume` instructs the `Spawner`
/// (only `Harness` supports it) to load the journal for the given
/// id and project the recorded `MessageAppended` events. The
/// variants are mutually exclusive — calling any of the setters
/// replaces the previous choice, so combining them is impossible
/// by construction.
enum Seed {
    Empty,
    Prompt(String),
    History(Vec<Arc<Message>>),
    Resume(AgentId),
}

impl<'a, S: Spawner + ?Sized> Spawn<'a, S> {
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

    /// Attach a caller-supplied [`Mailbox`]. The bundled
    /// [`Address`](crate::mailbox::Address) becomes the agent's
    /// external address; the inbox feeds the session. Lets
    /// multi-agent orchestrators wire shared mailboxes between
    /// agents.
    pub fn inbox(mut self, m: Mailbox) -> Self {
        self.inbox = Some(m);
        self
    }

    /// Replay the journal for `id` and use the projected
    /// `MessageAppended` history as the seed. Only valid on
    /// `Harness::spawn(agent).resume_from(id)` — `Cx::spawn` does
    /// not have a journal and returns an error if you try.
    /// Requires a `Journal` installed via
    /// `HarnessBuilder::journal(...)`. Replaces any previous seed.
    pub fn resume_from(mut self, id: AgentId) -> Self {
        self.seed = Seed::Resume(id);
        self
    }

    /// Dispatch the spawn. Returns the [`AgentHandle`] for the
    /// new agent.
    pub async fn execute(self) -> Result<AgentHandle> {
        let (seed, resume_from) = match self.seed {
            Seed::Empty => {
                return Err(Error::Provider(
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
