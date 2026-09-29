use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cancel::CancelCause;
use crate::cancel::CancelScope;
use crate::content::Content;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::AgentSpawned;
use crate::event::Event;
use crate::event::MessageAppended;
use crate::event::Unknown;
use crate::id::AgentId;
use crate::lineage::Lineage;
use crate::mailbox::Address;
use crate::mailbox::Delivery;
use crate::mailbox::InboxShared;
use crate::mailbox::Mailbox;
use crate::mailbox::Signal;
use crate::runtime::Agent;
use crate::runtime::RuntimeShared;
use crate::runtime::Writer;

/// An agent's view of the runtime, shared by its policy, middleware, and tools: its identity,
/// cancellation, messaging, events, extensions, and sub-agent spawning. Cheap to clone.
#[derive(Clone)]
pub struct Cx {
    pub(crate) inner: Arc<CxInner>,
}

pub(crate) struct CxInner {
    pub(crate) agent_id: AgentId,
    pub(crate) lineage: Lineage,
    pub(crate) scope: CancelScope,
    /// Fixed the first time it is read after the agent is cancelled.
    pub(crate) cause: OnceLock<CancelCause>,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    pub(crate) extensions: Extensions,
    pub(crate) rt: Arc<RuntimeShared>,
    pub(crate) turn: Arc<std::sync::atomic::AtomicU32>,
    pub(crate) inbox: Arc<InboxShared>,
    pub(crate) writer: Arc<Writer>,
}

impl Cx {
    /// A `Cx` for a new agent whose turn counter starts at `turn`. Every agent sees the runtime's
    /// extensions.
    pub(crate) fn for_agent(
        agent_id: AgentId,
        lineage: Lineage,
        turn: u32,
        scope: CancelScope,
        runtime: Arc<RuntimeShared>,
        inbox: Arc<InboxShared>,
        writer: Arc<Writer>,
    ) -> Self {
        Self {
            inner: Arc::new(CxInner {
                agent_id,
                lineage,
                scope,
                cause: OnceLock::new(),
                events: runtime.events.clone(),
                extensions: runtime.extensions.clone(),
                turn: Arc::new(std::sync::atomic::AtomicU32::new(turn)),
                rt: runtime,
                inbox,
                writer,
            }),
        }
    }

    /// This agent's id.
    pub fn agent_id(&self) -> AgentId {
        self.inner.agent_id
    }

    /// This agent's ancestors, nearest first.
    pub fn lineage(&self) -> &Lineage {
        &self.inner.lineage
    }

    /// The lineage of a child of this agent. Sub-agents spawned with [`Cx::spawn`] get it; pass it
    /// to [`SpawnBuilder::child_of`](crate::SpawnBuilder::child_of) to make an agent spawned
    /// elsewhere a child of this one.
    pub fn child_lineage(&self) -> Lineage {
        self.inner.lineage.child(self.inner.agent_id)
    }

    /// 1 for a root agent, parent depth + 1 for any other. Derived from [`lineage`](Self::lineage).
    pub fn depth(&self) -> usize {
        self.inner.lineage.depth()
    }

    /// Model calls this agent has started, counting those before a resume. During a call, that
    /// call's number.
    pub fn turn(&self) -> u32 {
        self.inner.turn.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// This agent's cancellation token. It is cancelled with the agent and its ancestors.
    /// Cancelling it directly records no cause: the agent then counts as cancelled only if the
    /// runtime is not shutting down when the cause is first read, and as shut down otherwise. Use
    /// [`cancel`](Self::cancel) instead.
    pub fn cancel_token(&self) -> CancellationToken {
        self.inner.scope.token()
    }

    /// Cancel this agent and its descendants.
    pub fn cancel(&self) {
        self.inner.scope.cancel();
    }

    /// Why this agent was cancelled; `None` while it is not. The cause is
    /// [`CancelCause::Cancelled`] if this agent, an ancestor whose token its own descends from, or
    /// a [`CancelScope`] it was spawned under was cancelled on purpose, and
    /// [`CancelCause::ShutDown`] if only the runtime's shutdown cancelled it. A token cancelled
    /// directly counts as a cancel unless the runtime is shutting down. The cause is fixed the
    /// first time it is read after the cancel.
    pub fn cancel_cause(&self) -> Option<CancelCause> {
        if !self.inner.scope.is_cancelled() {
            return None;
        }
        Some(*self.inner.cause.get_or_init(|| {
            if self.inner.scope.cancelled_on_purpose() || !self.inner.rt.is_shutting_down() {
                CancelCause::Cancelled
            } else {
                CancelCause::ShutDown
            }
        }))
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
            _ = self.inner.scope.token.cancelled() => Err(Error::Cancelled),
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
            _ = self.inner.scope.token.cancelled() => Err(Error::Cancelled),
            ready = self.inner.inbox.wait_for_signal() => ready,
        }
    }

    /// Send a telemetry event to observers and subscribers. Fails with [`Error::InvalidEvent`]
    /// for a [durable](Event::durable) event, which [`record`](Self::record) takes, and for an
    /// event that does not belong to this agent.
    pub fn emit<E: Event>(&self, event: E) -> Result<()> {
        if event.durable() {
            return Err(Error::InvalidEvent(format!(
                "`{}` is durable; record it with Cx::record",
                event.typetag_name()
            )));
        }
        self.check_owner(&event)?;
        self.telemetry(event);
        Ok(())
    }

    /// Journal a custom durable event of this agent, then send it to observers and subscribers.
    /// It takes its place in the agent's order: the journal and every observer see it in the same
    /// position relative to the agent's other durable events. Returns once it is journaled; a
    /// failed write is an [`Error::Journal`]. A write that has started completes even if this
    /// future is dropped, as when a cancel aborts the calling tool.
    ///
    /// Fails with [`Error::InvalidEvent`] for a telemetry event, an event that does not belong to
    /// this agent, and the runtime's own durable events ([`AgentSpawned`], [`MessageAppended`],
    /// [`AgentFinished`], [`Unknown`](crate::Unknown)). Fails with [`Error::Closed`] once the
    /// agent's `AgentFinished` is recorded.
    pub async fn record<E: Event>(&self, event: E) -> Result<()> {
        if !event.durable() {
            return Err(Error::InvalidEvent(format!(
                "`{}` is telemetry; send it with Cx::emit",
                event.typetag_name()
            )));
        }
        if is_core_event::<E>() {
            return Err(Error::InvalidEvent(format!(
                "`{}` is recorded only by the runtime",
                event.typetag_name()
            )));
        }
        self.check_owner(&event)?;
        self.inner.writer.record(&self.inner.rt, vec![Arc::new(event)]).await
    }

    fn check_owner(&self, event: &dyn Event) -> Result<()> {
        if event.agent() == Some(self.agent_id()) {
            return Ok(());
        }
        Err(Error::InvalidEvent(format!(
            "`{}` belongs to {:?}, not to agent {}",
            event.typetag_name(),
            event.agent(),
            self.agent_id()
        )))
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

    /// Begin spawning a sub-agent of this agent, with this agent's
    /// [`child_lineage`](Self::child_lineage) and a cancel token that is a child of this agent's.
    /// Configure the returned builder with
    /// [`prompt`](crate::SpawnBuilder::prompt) or [`history`](crate::SpawnBuilder::history), then
    /// [`execute`](crate::SpawnBuilder::execute) it.
    pub fn spawn(&self, agent: Agent) -> crate::spawn::SpawnBuilder<'_, Self> {
        crate::spawn::SpawnBuilder::new(self, agent)
    }

    /// Build a `Cx` for testing a `Tool` outside an agent. The returned `Cx` belongs to a "test
    /// agent" that never runs: it has a registered `AgentId`, an open inbox that nothing drains, a
    /// cancel token of its own that shutdown also cancels, and the runtime's extensions, but no
    /// session or policy. Requests made through it receive their replies.
    ///
    /// The test agent is a root agent. Sub-agents spawned from this `Cx` have it as their parent.
    /// It does not appear in the event log unless a tool emits or records events on its behalf.
    pub fn for_test(harness: &crate::runtime::Harness) -> Self {
        let shared = harness.shared.clone();
        let (id, inbox, _) =
            shared.mailbox().expect("the router registers a fresh agent id").into_parts();
        let inbox = inbox.shared().clone();
        let scope = shared.root.child();
        Self::for_agent(id, Lineage::root(), 0, scope, shared, inbox, Writer::new())
    }
}

/// Whether `E` is one of the durable events only the runtime records.
fn is_core_event<E: Event>() -> bool {
    let id = TypeId::of::<E>();
    [
        TypeId::of::<AgentSpawned>(),
        TypeId::of::<MessageAppended>(),
        TypeId::of::<AgentFinished>(),
        TypeId::of::<Unknown>(),
    ]
    .contains(&id)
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
            .field("lineage", &self.inner.lineage)
            .field("turn", &self.turn())
            .finish()
    }
}
