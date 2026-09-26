use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::content::Content;
use crate::error::Error;
use crate::error::Result;
use crate::event::Event;
use crate::id::AgentId;
use crate::mailbox::Address;
use crate::mailbox::Delivery;
use crate::mailbox::InboxShared;
use crate::mailbox::Mailbox;
use crate::mailbox::Signal;
use crate::runtime::Agent;
use crate::runtime::RuntimeShared;

/// An agent's view of the runtime, shared by its policy, middleware, and tools: its identity,
/// cancellation, messaging, events, extensions, and sub-agent spawning. Cheap to clone.
#[derive(Clone)]
pub struct Cx {
    pub(crate) inner: Arc<CxInner>,
}

pub(crate) struct CxInner {
    pub(crate) agent_id: AgentId,
    pub(crate) depth: usize,
    pub(crate) cancel: CancellationToken,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    pub(crate) extensions: Extensions,
    pub(crate) rt: Arc<RuntimeShared>,
    pub(crate) turn: Arc<std::sync::atomic::AtomicU32>,
    pub(crate) inbox: Arc<InboxShared>,
}

impl Cx {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        agent_id: AgentId,
        depth: usize,
        cancel: CancellationToken,
        events: mpsc::UnboundedSender<Arc<dyn Event>>,
        extensions: Extensions,
        rt: Arc<RuntimeShared>,
        turn: Arc<std::sync::atomic::AtomicU32>,
        inbox: Arc<InboxShared>,
    ) -> Self {
        Self {
            inner: Arc::new(CxInner {
                agent_id,
                depth,
                cancel,
                events,
                extensions,
                rt,
                turn,
                inbox,
            }),
        }
    }

    /// A `Cx` for a new agent whose turn counter starts at `turn`. Every agent sees the runtime's
    /// extensions.
    pub(crate) fn for_agent(
        agent_id: AgentId,
        depth: usize,
        turn: u32,
        cancel: CancellationToken,
        runtime: Arc<RuntimeShared>,
        inbox: Arc<InboxShared>,
    ) -> Self {
        let extensions = runtime.extensions.clone();
        let turn = Arc::new(std::sync::atomic::AtomicU32::new(turn));
        Self::new(agent_id, depth, cancel, runtime.events.clone(), extensions, runtime, turn, inbox)
    }

    /// This agent's id.
    pub fn agent_id(&self) -> AgentId {
        self.inner.agent_id
    }

    /// 1 for a root agent, parent depth + 1 for a sub-agent.
    pub fn depth(&self) -> usize {
        self.inner.depth
    }

    /// Model calls this agent has started, counting those before a resume. During a call, that
    /// call's number.
    pub fn turn(&self) -> u32 {
        self.inner.turn.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// This agent's cancellation token. It is cancelled with the agent and its ancestors.
    pub fn cancel_token(&self) -> CancellationToken {
        self.inner.cancel.clone()
    }

    /// Cancel this agent and its descendants.
    pub fn cancel(&self) {
        self.inner.cancel.cancel();
    }

    /// Reserve an inbox for an agent this agent will spawn. See [`Mailbox`].
    pub fn mailbox(&self) -> Result<Mailbox> {
        self.inner.rt.mailbox()
    }

    /// The address of agent `id`, routed through this runtime's router.
    pub fn address_of(&self, id: AgentId) -> Address {
        self.inner.rt.address_of(id)
    }

    /// Send `content` to `to`, attributed to this agent.
    pub async fn send(&self, to: &Address, content: Content) -> Result<()> {
        let delivery = Delivery::new(Some(self.agent_id()), content, None, None);
        to.send(Signal::Deliver(delivery)).await
    }

    /// Send `content` to `to` and wait for the recipient to answer with [`Cx::reply`]. The reply
    /// is handed straight to this call and never enters this agent's inbox. Fails with
    /// [`Error::Cancelled`] if this agent is cancelled and [`Error::Closed`] if this agent finishes
    /// first. Closing this agent's inbox does not affect a request in flight.
    pub async fn request(&self, to: &Address, content: Content) -> Result<Delivery> {
        let me = self.agent_id();
        let correlation = uuid::Uuid::now_v7();
        let mut pending = self.inner.inbox.expect_reply(correlation)?;
        to.send(Signal::Deliver(Delivery::new(Some(me), content, Some(correlation), Some(me))))
            .await?;
        tokio::select! {
            biased;
            _ = self.inner.cancel.cancelled() => Err(Error::Cancelled),
            reply = pending.wait() => reply,
        }
    }

    /// Answer `to` with `content`. Fails with [`Error::NoReplyTo`] if its sender did not ask for a
    /// reply.
    pub async fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        let reply_to = to.reply_to().ok_or(Error::NoReplyTo)?;
        let delivery = Delivery::new(Some(self.agent_id()), content, to.correlation(), None);
        self.address_of(reply_to).send(Signal::Deliver(delivery)).await
    }

    /// Wait until this agent's inbox holds at least one signal, a delivery or an interrupt.
    /// Consumes nothing: the policy still drains the inbox and handles the signal. Fails with
    /// [`Error::Closed`] if the inbox closes and [`Error::Cancelled`] if this agent is cancelled.
    pub async fn wait_for_signal(&self) -> Result<()> {
        tokio::select! {
            biased;
            _ = self.inner.cancel.cancelled() => Err(Error::Cancelled),
            ready = self.inner.inbox.wait_for_signal() => ready,
        }
    }

    /// Send a telemetry event to observers and subscribers. Fails with [`Error::InvalidEvent`]
    /// for a [durable](Event::durable) event, which only the runtime records, and for an event
    /// that does not belong to this agent.
    pub fn emit<E: Event>(&self, event: E) -> Result<()> {
        if event.durable() {
            return Err(Error::InvalidEvent(format!(
                "`{}` is durable; only the runtime records durable events",
                event.typetag_name()
            )));
        }
        if event.agent() != Some(self.agent_id()) {
            return Err(Error::InvalidEvent(format!(
                "`{}` belongs to {:?}, not to the emitting agent {}",
                event.typetag_name(),
                event.agent(),
                self.agent_id()
            )));
        }
        self.telemetry(event);
        Ok(())
    }

    /// Send an event the runtime built for this agent.
    pub(crate) fn telemetry<E: Event>(&self, event: E) {
        let _ = self.inner.events.send(Arc::new(event));
    }

    /// The runtime extension of type `T`, registered with
    /// [`HarnessBuilder::extension`](crate::HarnessBuilder::extension).
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner.extensions.get::<T>()
    }

    /// Every runtime extension.
    pub fn extensions(&self) -> &Extensions {
        &self.inner.extensions
    }

    /// Begin spawning a sub-agent of this agent. Configure the returned builder with
    /// [`prompt`](crate::SpawnBuilder::prompt) or [`history`](crate::SpawnBuilder::history), then
    /// [`execute`](crate::SpawnBuilder::execute) it.
    pub fn spawn(&self, agent: Agent) -> crate::spawn::SpawnBuilder<'_, Self> {
        crate::spawn::SpawnBuilder::new(self, agent)
    }

    /// Build a `Cx` for testing a `Tool` outside an agent. The returned `Cx` belongs to a "test
    /// agent" that never runs: it has a registered `AgentId`, an open inbox that nothing drains, a
    /// real cancel token, and the runtime's extensions, but no session or policy. Requests made
    /// through it receive their replies.
    ///
    /// Sub-agents spawned from this `Cx` have the test agent's `AgentId` as their `parent`. The
    /// test agent itself does not appear in the event log unless a tool emits events on its
    /// behalf.
    pub fn for_test(harness: &crate::runtime::Harness) -> Self {
        let shared = harness.shared.clone();
        let (id, inbox, _) =
            shared.mailbox().expect("the router registers a fresh agent id").into_parts();
        let inbox = inbox.shared().clone();
        Self::for_agent(id, 0, 0, shared.cancel_root.clone(), shared, inbox)
    }
}

/// A type map of shared values, one per type.
#[derive(Default, Clone)]
pub struct Extensions {
    map: Arc<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Extensions {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Store `value`, replacing any value of the same type.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) {
        let map = Arc::make_mut(&mut self.map);
        map.insert(TypeId::of::<T>(), Arc::new(value));
    }

    /// The value of type `T`.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.map.get(&TypeId::of::<T>()).and_then(|v| v.downcast_ref::<T>())
    }
}

impl std::fmt::Debug for Extensions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Extensions").field("entries", &self.map.len()).finish()
    }
}

impl std::fmt::Debug for Cx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cx")
            .field("agent_id", &self.inner.agent_id)
            .field("depth", &self.inner.depth)
            .field("turn", &self.turn())
            .finish()
    }
}
