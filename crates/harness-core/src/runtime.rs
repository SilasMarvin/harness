mod agent;
mod call;
mod writer;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

pub use agent::Agent;
pub use agent::AgentHandle;
use agent::SpawnTerminal;
use async_trait::async_trait;
use call::ModelCallTerminal;
use call::ToolCallTerminal;
pub(crate) use call::run_tool_chain;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
pub(crate) use writer::Writer;

use crate::cancel::CancelScope;
use crate::config::RuntimeConfig;
use crate::content::Content;
use crate::context::Extensions;
use crate::error::Error;
use crate::error::Result;
use crate::event::Event;
use crate::event_bus::EventBus;
use crate::event_bus::Observer;
use crate::event_bus::ObserverQueue;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::journal::NoopJournal;
use crate::journal::Record;
use crate::mailbox::Address;
use crate::mailbox::Delivery;
use crate::mailbox::Endpoint;
use crate::mailbox::Mailbox;
use crate::mailbox::Signal;
use crate::middleware::ContextUpdate;
use crate::middleware::Middleware;
use crate::middleware::ModelCall;
use crate::middleware::Spawn;
use crate::middleware::Terminal;
use crate::middleware::ToolCall;
use crate::router::Router;

pub(crate) struct RuntimeShared {
    pub(crate) spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    context_mw: Vec<Arc<dyn Middleware<ContextUpdate>>>,
    pub(crate) tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    pub(crate) spawn_terminal: Arc<dyn Terminal<Spawn>>,
    pub(crate) model_terminal: Arc<dyn Terminal<ModelCall>>,
    pub(crate) tool_terminal: Arc<dyn Terminal<ToolCall>>,
    pub(crate) extensions: Extensions,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    /// The event bus holds the only strong sender, so subscribers see the channel close once the
    /// bus stops.
    pub(crate) broadcast: tokio::sync::broadcast::WeakSender<Arc<dyn Event>>,
    pub(crate) live_agents: Arc<AtomicUsize>,
    pub(crate) config: Arc<RuntimeConfig>,
    /// Every agent's scope descends from it. Shutdown cancels its token without marking it.
    pub(crate) root: CancelScope,
    /// Replaced once shutdown has stopped every agent, so the runtime no longer holds the
    /// journal.
    journal: parking_lot::RwLock<Arc<dyn Journal>>,
    pub(crate) router: Arc<Router>,
    /// Running agents and shielded journal writes, drained before the event bus closes.
    pub(crate) tasks: TaskTracker,
    pub(crate) shutting_down: AtomicBool,
}

impl RuntimeShared {
    pub(crate) fn mailbox(&self) -> Mailbox {
        Mailbox::reserve(self.router.clone(), Some(self.events.downgrade()))
    }

    pub(crate) fn journal(&self) -> Arc<dyn Journal> {
        self.journal.read().clone()
    }

    /// Drop the runtime's reference to its journal, once no agent can write to it. Anything
    /// that still tries fails with [`Error::ShutDown`].
    fn release_journal(&self) {
        *self.journal.write() = Arc::new(Released);
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub(crate) fn address_of(&self, id: AgentId) -> Address {
        Address::new(id, self.router.clone())
    }

    /// Count one more live agent until the returned reservation drops. Returns the count
    /// including this reservation.
    pub(crate) fn reserve_live(&self) -> (LiveReservation, usize) {
        let live = self.live_agents.fetch_add(1, Ordering::SeqCst) + 1;
        (LiveReservation { live_agents: self.live_agents.clone() }, live)
    }
}

/// The journal of a runtime that has shut down: it refuses everything.
struct Released;

#[async_trait]
impl Journal for Released {
    async fn append(&self, _events: &[Arc<dyn Event>]) -> Result<()> {
        Err(Error::ShutDown)
    }
    fn load(&self, _agent: AgentId) -> futures::stream::BoxStream<'static, Result<Record>> {
        Box::pin(futures::stream::once(async { Err(Error::ShutDown) }))
    }
    fn agents(&self) -> futures::stream::BoxStream<'static, Result<AgentId>> {
        Box::pin(futures::stream::once(async { Err(Error::ShutDown) }))
    }
}

/// One slot in the runtime's live-agent count, held from before the spawn chain runs until the
/// spawn fails or the agent finishes.
pub(crate) struct LiveReservation {
    live_agents: Arc<AtomicUsize>,
}

impl Drop for LiveReservation {
    fn drop(&mut self) {
        self.live_agents.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The runtime: spawns agents, routes their messages, journals their durable events, and fans
/// events out to observers. Build one with [`Harness::builder`].
///
/// Its agents live only as long as it does. Dropping it stops them as
/// [`shutdown`](Self::shutdown) does, so an agent's [`join`](crate::AgentHandle::join) returns
/// [`Error::ShutDown`], but without waiting for them: their `AgentFinished` events and the
/// observers' last events may be lost. The runtime releases the journal once they have stopped.
/// Call `shutdown` first, and keep the harness alive until its agents have finished. A harness
/// built and dropped in one statement, as in `Harness::builder().build().spawn(..)`, stops its
/// agent at the end of that statement.
pub struct Harness {
    pub(crate) shared: Arc<RuntimeShared>,
    bus: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    bus_stop: CancellationToken,
}

impl Harness {
    /// A builder with no observers, journal, extensions, or middleware.
    pub fn builder() -> HarnessBuilder {
        HarnessBuilder::new()
    }

    /// Begin spawning a root agent. Configure the returned builder with
    /// [`prompt`](crate::SpawnBuilder::prompt), [`history`](crate::SpawnBuilder::history), or
    /// [`resume_from`](crate::SpawnBuilder::resume_from), then
    /// [`execute`](crate::SpawnBuilder::execute) it.
    pub fn spawn(&self, agent: Agent) -> crate::spawn::SpawnBuilder<'_, Self> {
        crate::spawn::SpawnBuilder::new(self, agent)
    }

    /// Reserve an inbox under a fresh id for an agent about to be spawned. See [`Mailbox`].
    pub fn mailbox(&self) -> Mailbox {
        self.shared.mailbox()
    }

    /// Register an [`Endpoint`] under a fresh id, for code outside any agent to receive
    /// deliveries, send, make requests, and reply.
    pub fn endpoint(&self) -> Endpoint {
        Endpoint::new(self.shared.router.clone())
    }

    /// The address of agent `id`.
    pub fn address_of(&self, id: AgentId) -> Address {
        self.shared.address_of(id)
    }

    /// Send `content` to `to` from outside any agent; the delivery's `from` is `None`.
    pub async fn send(&self, to: &Address, content: Content) -> Result<()> {
        to.send(Signal::Deliver(Delivery::new(None, content, None, None))).await
    }

    /// A receiver of every event emitted from now on. A receiver that falls
    /// [`RuntimeConfig::broadcast_capacity`] events behind lags and skips the oldest. Once
    /// [`shutdown`](Self::shutdown) has delivered the last event, receivers report the channel
    /// closed.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<dyn Event>> {
        match self.shared.broadcast.upgrade() {
            Some(sender) => sender.subscribe(),
            None => tokio::sync::broadcast::channel(1).1,
        }
    }

    /// Cancel every agent and wait for each to finish, so its `AgentFinished` is journaled, then
    /// drop the runtime's reference to the journal, so it can be reopened once no other code holds
    /// it. Then deliver every event already emitted to
    /// observers and wait for each observer to process its queue. Spawning afterwards fails with
    /// [`Error::ShutDown`]. Idempotent and cancel-safe: concurrent or retried calls all wait for
    /// the observer queues to drain.
    ///
    /// Waits without a timeout for admitted journal writes, every agent's policy to return and
    /// every observer to drain its queue. A policy must stop on cancellation; a journal append
    /// or [`Observer::observe`] that never returns blocks shutdown.
    ///
    /// Shutdown is not a cancel: an agent it stops reports
    /// [`CancelCause::ShutDown`](crate::CancelCause::ShutDown) from
    /// [`Cx::cancel_cause`](crate::Cx::cancel_cause) and finishes with [`Error::ShutDown`] where
    /// it would have finished with [`Error::Cancelled`].
    pub async fn shutdown(&self) {
        self.stop_agents();
        self.shared.tasks.wait().await;
        self.shared.release_journal();
        self.bus_stop.cancel();
        let mut bus = self.bus.lock().await;
        if let Some(task) = bus.as_mut() {
            let _ = task.await;
            *bus = None;
        }
    }

    fn stop_agents(&self) {
        self.shared.shutting_down.store(true, Ordering::SeqCst);
        self.shared.root.token.cancel();
        self.shared.tasks.close();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop_agents();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let shared = self.shared.clone();
            runtime.spawn(async move {
                shared.tasks.wait().await;
                shared.release_journal();
            });
        }
    }
}

/// Configures a [`Harness`].
pub struct HarnessBuilder {
    observers: Vec<Arc<dyn Observer>>,
    journal: Option<Arc<dyn Journal>>,
    extensions: Extensions,
    spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    context_mw: Vec<Arc<dyn Middleware<ContextUpdate>>>,
    tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    config: RuntimeConfig,
}

impl HarnessBuilder {
    /// Same as [`Harness::builder`].
    pub fn new() -> Self {
        Self {
            observers: Vec::new(),
            journal: None,
            extensions: Extensions::new(),
            spawn_mw: Vec::new(),
            model_mw: Vec::new(),
            context_mw: Vec::new(),
            tool_mw: Vec::new(),
            config: RuntimeConfig::default(),
        }
    }

    /// Add an observer of every event.
    pub fn observer(mut self, o: Arc<dyn Observer>) -> Self {
        self.observers.push(o);
        self
    }

    /// Journal every agent's durable events to `j`. Without one, the runtime uses
    /// [`NoopJournal`] and nothing can be resumed.
    pub fn journal(mut self, j: Arc<dyn Journal>) -> Self {
        self.journal = Some(j);
        self
    }

    /// Register a value every agent in this runtime can read via [`Cx::get`](crate::Cx::get).
    pub fn extension<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.extensions.insert(value);
        self
    }

    /// Wrap every agent's spawn chain in `m`. Earlier layers run outside later ones.
    pub fn layer_spawn(mut self, m: Arc<dyn Middleware<Spawn>>) -> Self {
        self.spawn_mw.push(m);
        self
    }

    /// Wrap every agent's model-call chain in `m`. Earlier layers run outside later ones.
    pub fn layer_model(mut self, m: Arc<dyn Middleware<ModelCall>>) -> Self {
        self.model_mw.push(m);
        self
    }

    /// Wrap every agent's context chain in `m`, run by `Session::build_request`. Earlier layers
    /// run outside later ones.
    pub fn layer_context(mut self, m: Arc<dyn Middleware<ContextUpdate>>) -> Self {
        self.context_mw.push(m);
        self
    }

    /// Wrap every agent's tool-call chain in `m`. Earlier layers run outside later ones.
    pub fn layer_tool(mut self, m: Arc<dyn Middleware<ToolCall>>) -> Self {
        self.tool_mw.push(m);
        self
    }

    /// Replace the default [`RuntimeConfig`].
    pub fn config(mut self, c: RuntimeConfig) -> Self {
        self.config = c;
        self
    }

    /// Start the runtime. Must be called within a Tokio runtime.
    pub fn build(self) -> Harness {
        let model_mw = self.model_mw;
        let spawn_mw = self.spawn_mw;
        let config = Arc::new(self.config);

        let live_agents = Arc::new(AtomicUsize::new(0));
        let (events_tx, events_rx) = mpsc::unbounded_channel::<Arc<dyn Event>>();

        let (broadcast, _) = tokio::sync::broadcast::channel(config.broadcast_capacity.get());

        let observers = self
            .observers
            .into_iter()
            .map(|observer| {
                let queue = Arc::new(ObserverQueue::new(config.observer_queue_capacity));
                let task = tokio::spawn({
                    let queue = queue.clone();
                    async move {
                        while let Some(ev) = queue.recv().await {
                            observer.observe(&*ev).await;
                        }
                    }
                });
                (queue, task)
            })
            .collect();

        let bus_stop = CancellationToken::new();
        let weak_broadcast = broadcast.downgrade();
        let bus = EventBus { observers, broadcast, stop: bus_stop.clone() };
        let bus = tokio::spawn(bus.run(events_rx));

        let shared = Arc::new(RuntimeShared {
            spawn_mw,
            model_mw,
            context_mw: self.context_mw,
            tool_mw: self.tool_mw,
            spawn_terminal: Arc::new(SpawnTerminal),
            model_terminal: Arc::new(ModelCallTerminal),
            tool_terminal: Arc::new(ToolCallTerminal),
            extensions: self.extensions,
            events: events_tx,
            broadcast: weak_broadcast,
            live_agents,
            config,
            root: CancelScope::new(),
            journal: parking_lot::RwLock::new(
                self.journal.unwrap_or_else(|| Arc::new(NoopJournal)),
            ),
            router: Arc::new(Router::default()),
            tasks: TaskTracker::new(),
            shutting_down: AtomicBool::new(false),
        });

        Harness { shared, bus: tokio::sync::Mutex::new(Some(bus)), bus_stop }
    }
}

impl Default for HarnessBuilder {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "a panic with no message".to_string()
    }
}
