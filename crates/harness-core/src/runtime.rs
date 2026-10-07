use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use futures::FutureExt;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::cancel::CancelCause;
use crate::cancel::CancelScope;
use crate::config::RuntimeConfig;
use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::context::Cx;
use crate::context::Extensions;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::AgentSpawned;
use crate::event::Event;
use crate::event::MessageAppended;
use crate::event::ModelAttempt;
use crate::event::ModelAttemptFailed;
use crate::event::TextDelta;
use crate::event::ThinkingDelta;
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
use crate::mailbox::InboxShared;
use crate::mailbox::Mailbox;
use crate::mailbox::Signal;
use crate::middleware::ContextUpdate;
use crate::middleware::ContextUpdateTerminal;
use crate::middleware::Middleware;
use crate::middleware::ModelCall;
use crate::middleware::ModelCallReq;
use crate::middleware::Outcome;
use crate::middleware::Spawn;
use crate::middleware::SpawnReq;
use crate::middleware::Terminal;
use crate::middleware::ToolCall;
use crate::middleware::ToolInvoke;
use crate::middleware::compose;
use crate::policy::Policy;
use crate::provider::Delta;
use crate::provider::ModelParams;
use crate::provider::Provider;
use crate::router::Router;
use crate::session::HistorySnapshot;
use crate::session::Session;
use crate::session::panic_message;
use crate::session::run_provider_stream;
use crate::tool::ToolSet;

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
        Mailbox::reserve(self.router.clone())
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

/// The single path for one agent's durable events. Each write holds the agent's lock from the
/// journal append through the hand-off to observers, so the journal and every observer see the
/// agent's events in the same order even when its tools record concurrently.
pub(crate) struct Writer {
    state: Arc<tokio::sync::Mutex<WriteState>>,
}

#[derive(Default)]
struct WriteState {
    finished: bool,
    /// Retained even when the caller abandons the shielded write.
    failure: Option<Error>,
}

impl Writer {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { state: Arc::new(tokio::sync::Mutex::new(WriteState::default())) })
    }

    /// Journal durable `events`, then emit them to observers. Fails with [`Error::Closed`] once
    /// the agent has finished; any journal failure is an [`Error::Journal`].
    pub(crate) async fn record(
        &self,
        rt: &RuntimeShared,
        events: Vec<Arc<dyn Event>>,
    ) -> Result<()> {
        let state = self.state.clone().lock_owned().await;
        if state.finished {
            return Err(Error::Closed);
        }
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        Self::write(rt, state, events).await
    }

    /// Record the agent's `AgentFinished`. Every later write fails with [`Error::Closed`], even if
    /// this one fails.
    async fn finish(
        &self,
        rt: &RuntimeShared,
        agent: AgentId,
        cancel_cause: Option<CancelCause>,
        result: Result<Arc<Message>>,
    ) -> Result<Arc<Message>> {
        let mut state = self.state.clone().lock_owned().await;
        if state.finished {
            return Err(Error::Closed);
        }
        state.finished = true;
        let result = match (&state.failure, result) {
            (Some(failure), Err(error)) if failure.to_string() != error.to_string() => {
                Err(Error::Journal(format!("{failure} (the agent had failed: {error})")))
            }
            (Some(failure), _) => Err(failure.clone()),
            (None, result) => result,
        };
        let message = result.as_ref().ok().cloned();
        let error = result.as_ref().err().map(ToString::to_string);
        let finished = AgentFinished { agent, message, error: error.clone(), cancel_cause };
        match Self::write(rt, state, vec![Arc::new(finished)]).await {
            Ok(()) => result,
            Err(Error::Journal(e)) => Err(Error::Journal(match error {
                Some(agent_error) => format!("{e} (the agent had failed: {agent_error})"),
                None => e,
            })),
            Err(e) => Err(e),
        }
    }

    async fn write(
        rt: &RuntimeShared,
        mut state: tokio::sync::OwnedMutexGuard<WriteState>,
        events: Vec<Arc<dyn Event>>,
    ) -> Result<()> {
        let journal = rt.journal();
        let observers = rt.events.clone();
        // Runs to completion even if the caller is dropped, so an event that reaches the journal
        // always reaches observers too, and the lock is held until it has.
        let write = rt.tasks.spawn(async move {
            let result = AssertUnwindSafe(async { journal.append(&events).await })
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| {
                    Err(Error::Journal(format!(
                        "journal write panicked: {}",
                        panic_message(&panic)
                    )))
                })
                .map_err(|e| match e {
                    Error::Journal(_) => e,
                    other => Error::Journal(other.to_string()),
                });
            if let Err(error) = result {
                state.failure.get_or_insert_with(|| error.clone());
                return Err(error);
            }
            for ev in events {
                let _ = observers.send(ev);
            }
            Ok(())
        });
        write.await.map_err(|e| Error::Journal(format!("journal write panicked: {e}")))?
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
pub struct Harness {
    pub(crate) shared: Arc<RuntimeShared>,
    bus: parking_lot::Mutex<Option<JoinHandle<()>>>,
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
    /// [`Error::ShutDown`]. Idempotent.
    ///
    /// Waits without a timeout for admitted journal writes, every agent's policy to return and
    /// every observer to drain its queue. A policy must stop on cancellation; a journal append
    /// or [`Observer::observe`] that never returns blocks shutdown.
    ///
    /// Shutdown is not a cancel: an agent it stops reports [`CancelCause::ShutDown`] from
    /// [`Cx::cancel_cause`] and finishes with [`Error::ShutDown`] where it would have finished
    /// with [`Error::Cancelled`].
    pub async fn shutdown(&self) {
        self.stop_agents();
        self.shared.tasks.wait().await;
        self.shared.release_journal();
        self.bus_stop.cancel();
        let bus = self.bus.lock().take();
        if let Some(bus) = bus {
            let _ = bus.await;
        }
    }

    fn stop_agents(&self) {
        self.shared.shutting_down.store(true, Ordering::SeqCst);
        self.shared.root.token.cancel();
        self.shared.tasks.close();
    }
}

/// Dropping a harness stops its agents as [`shutdown`](Harness::shutdown) does, without waiting
/// for them: their `AgentFinished` events and the observers' last events may be lost. The runtime
/// releases the journal once they have stopped. Call `shutdown` first.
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

        Harness { shared, bus: parking_lot::Mutex::new(Some(bus)), bus_stop }
    }
}

impl Default for HarnessBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// What to spawn: a provider, a policy, instructions, tools, per-agent middleware, and model
/// params.
#[derive(Clone)]
pub struct Agent {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) instructions: Option<String>,
    pub(crate) tools: Vec<Arc<dyn crate::tool::Tool>>,
    pub(crate) spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    context_mw: Vec<Arc<dyn Middleware<ContextUpdate>>>,
    pub(crate) tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    pub(crate) policy: Arc<dyn Policy>,
    pub(crate) params: ModelParams,
}

impl Agent {
    /// An agent with no tools, no middleware, and default params.
    pub fn new(provider: Arc<dyn Provider>, policy: Arc<dyn Policy>) -> Self {
        Self {
            provider,
            instructions: None,
            tools: Vec::new(),
            spawn_mw: Vec::new(),
            model_mw: Vec::new(),
            context_mw: Vec::new(),
            tool_mw: Vec::new(),
            policy,
            params: ModelParams::default(),
        }
    }

    /// Give the agent a system prompt. A spawn puts it at the head of the agent's history, as a
    /// [`Message::system`] journaled with the rest of the seed. A resumed agent keeps the
    /// instructions journaled when it was first spawned; these are not applied again.
    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = Some(text.into());
        self
    }

    /// Give the agent `tool`.
    pub fn tool(mut self, tool: Arc<dyn crate::tool::Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// The agent's tools.
    pub fn tools(&self) -> &[Arc<dyn crate::tool::Tool>] {
        &self.tools
    }

    /// Wrap this agent's spawn chain in `m`, inside the runtime's layers.
    pub fn layer_spawn(mut self, m: Arc<dyn Middleware<Spawn>>) -> Self {
        self.spawn_mw.push(m);
        self
    }

    /// Wrap this agent's model-call chain in `m`, inside the runtime's layers.
    pub fn layer_model(mut self, m: Arc<dyn Middleware<ModelCall>>) -> Self {
        self.model_mw.push(m);
        self
    }

    /// Wrap this agent's context chain in `m`, run by `Session::build_request`, inside the
    /// runtime's layers.
    pub fn layer_context(mut self, m: Arc<dyn Middleware<ContextUpdate>>) -> Self {
        self.context_mw.push(m);
        self
    }

    /// Wrap this agent's tool-call chain in `m`, inside the runtime's layers.
    pub fn layer_tool(mut self, m: Arc<dyn Middleware<ToolCall>>) -> Self {
        self.tool_mw.push(m);
        self
    }

    /// Replace the agent's model params.
    pub fn params(mut self, params: ModelParams) -> Self {
        self.params = params;
        self
    }
}

/// A spawned agent. Dropping the handle leaves the agent running and reachable at its address;
/// stop it with [`close`](Self::close), [`cancel`](Self::cancel), or an interrupt.
pub struct AgentHandle {
    id: AgentId,
    scope: CancelScope,
    address: Address,
    inbox: Arc<InboxShared>,
    snapshot_rx: watch::Receiver<HistorySnapshot>,
    join: Join,
    finished: watch::Receiver<Option<Result<Arc<Message>>>>,
}

enum Join {
    Running(JoinHandle<Result<Arc<Message>>>),
    Done(Result<Arc<Message>>),
}

impl AgentHandle {
    /// The agent's id.
    pub fn id(&self) -> AgentId {
        self.id
    }

    /// The agent's address.
    pub fn address(&self) -> Address {
        self.address.clone()
    }

    /// Cancel the agent and its descendants.
    pub fn cancel(&self) {
        self.scope.cancel();
    }

    /// Own cancellation independently of this detachable handle.
    pub fn lease(&self) -> crate::AgentLease {
        crate::AgentLease { scope: self.scope.clone(), finished: self.finished.clone() }
    }

    /// The agent's latest history.
    pub fn snapshot(&self) -> Arc<HistorySnapshot> {
        Arc::new(self.snapshot_rx.borrow().clone())
    }

    /// Close the agent's inbox: the agent still receives the signals already queued, then
    /// [`Session::next_signal`] fails with [`Error::Closed`], so a policy that waits on its inbox
    /// exits. Further sends fail with [`Error::UnknownAgent`]; replies to the agent's in-flight
    /// [`Cx::request`]s still arrive.
    pub fn close(&self) {
        self.inbox.close();
    }

    /// Wait for the agent to finish and return its policy's result. Once it has, every later
    /// call returns the same result at once.
    ///
    /// Cancel-safe: if this future is dropped, as when a timeout around it expires, the handle
    /// still works, so the caller can [`cancel`](Self::cancel) the agent or join again.
    ///
    /// Joining leaves the inbox open, so agents can keep messaging each other while they are
    /// joined. An agent whose policy runs until its inbox closes, such as one serving deliveries,
    /// finishes only after [`close`](Self::close), an interrupt, or cancellation.
    pub async fn join(&mut self) -> Result<Arc<Message>> {
        if let Join::Running(task) = &mut self.join {
            let result = task.await.unwrap_or_else(|e| Err(Error::Join(e.to_string())));
            self.join = Join::Done(result);
        }
        match &self.join {
            Join::Done(result) => result.clone(),
            Join::Running(_) => unreachable!("a finished join is stored"),
        }
    }
}

/// Takes a running agent out of the router when dropped: removes its route, then closes its
/// inbox, so a send after the agent finishes consistently fails with [`Error::UnknownAgent`].
struct Running {
    id: AgentId,
    inbox: Arc<InboxShared>,
    router: Arc<Router>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.router.unregister(self.id);
        self.inbox.finish();
    }
}

struct SpawnTerminal;

#[async_trait]
impl Terminal<Spawn> for SpawnTerminal {
    async fn run(&self, req: SpawnReq) -> Result<AgentHandle> {
        let Agent {
            provider,
            instructions,
            tools,
            spawn_mw: _,
            model_mw,
            context_mw,
            tool_mw,
            policy,
            params,
        } = req.agent;

        let shared = req.runtime;
        if shared.tasks.is_closed() {
            return Err(Error::ShutDown);
        }
        let owned = req.owned;
        let ownership = owned.as_ref().map(crate::OwnedAgents::reserve).transpose()?;
        let tools = Arc::new(ToolSet::new(tools));

        let scope = req.parent_scope.child();
        let mailbox = match req.inbox {
            Some(mailbox) => mailbox,
            None => shared.mailbox(),
        };
        let address = mailbox.address();
        let (child_id, inbox, router) = mailbox.into_parts();
        let running = Running { id: child_id, inbox: inbox.shared().clone(), router };
        let live = req.reservation;
        let (snap_tx, snap_rx) = watch::channel(HistorySnapshot { messages: Vec::new(), turn: 0 });

        let is_resumed = req.resumed.is_some();
        let resumed = req.resumed.unwrap_or_default();
        let instructions =
            instructions.filter(|_| !is_resumed).map(|i| Arc::new(Message::system(i)));
        let appended: Vec<Arc<Message>> =
            req.repair.into_iter().chain(instructions).chain(req.seed).collect();
        let added_turns =
            u32::try_from(appended.iter().filter(|m| m.role == Role::Assistant).count())
                .map_err(|_| Error::InvalidSpawn("turn counter exhausted".into()))?;
        let turn = req
            .resumed_turn
            .unwrap_or(0)
            .checked_add(added_turns)
            .ok_or_else(|| Error::InvalidSpawn("turn counter exhausted".into()))?;
        let writer = Writer::new();
        let mut child_cx = Cx::for_agent(
            child_id,
            req.lineage.clone(),
            turn,
            scope.clone(),
            shared.clone(),
            inbox.shared().clone(),
            writer.clone(),
        );
        if let Some(owned) = owned {
            child_cx = child_cx.with_invocation_extension(owned);
        }
        let closer = inbox.shared().clone();
        let agent_cx = child_cx.clone();

        let spawned: Arc<dyn Event> = Arc::new(AgentSpawned {
            agent: child_id,
            lineage: req.lineage,
            policy: policy.name().into_owned(),
            resumed: is_resumed,
            tool_use: req.tool_use,
        });
        let appended_events = appended.iter().map(|m| {
            let message = m.clone();
            Arc::new(MessageAppended { agent: child_id, message, usage: None, stop: None })
                as Arc<dyn Event>
        });
        writer.record(&shared, std::iter::once(spawned).chain(appended_events).collect()).await?;

        let mut history = resumed;
        history.extend(appended);
        let _ = snap_tx.send(HistorySnapshot { messages: history.clone(), turn });

        let session = Session {
            cx: child_cx,
            provider,
            params,
            tools,
            context_chain: compose(
                &shared.context_mw,
                &context_mw,
                Arc::new(ContextUpdateTerminal),
            ),
            model_chain: compose(&shared.model_mw, &model_mw, shared.model_terminal.clone()),
            tool_chain: compose(&shared.tool_mw, &tool_mw, shared.tool_terminal.clone()),
            history,
            inbox,
            snapshot_tx: snap_tx,
            config: shared.config.clone(),
            last_reply: req.last_reply,
            measured_samples: Default::default(),
            appending: false,
        };

        let (finished_tx, finished_rx) = watch::channel(None);
        let join = shared.tasks.spawn({
            let shared = shared.clone();
            async move {
                let completed = AgentCompletion(finished_tx);
                let result = AssertUnwindSafe(policy.run(session))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|panic| {
                        Err(Error::Join(format!("policy panicked: {}", panic_message(&panic))))
                    });
                running.inbox.close();
                let cause = agent_cx.cancel_cause();
                // Sub-agents never outlive their parent.
                agent_cx.inner.children.cancel();
                let result = match result {
                    Err(Error::Cancelled) if cause == Some(CancelCause::ShutDown) => {
                        Err(Error::ShutDown)
                    }
                    other => other,
                };
                let result = writer.finish(&shared, child_id, cause, result).await;
                // Only now may the id be resumed: its `AgentFinished` precedes a resume's
                // `AgentSpawned`.
                drop(running);
                drop(live);
                completed.0.send_replace(Some(result.clone()));
                result
            }
        });

        let handle = AgentHandle {
            id: child_id,
            scope,
            address,
            inbox: closer,
            snapshot_rx: snap_rx,
            join: Join::Running(join),
            finished: finished_rx,
        };
        if let Some(ownership) = ownership {
            ownership.register(&handle);
        }
        Ok(handle)
    }
}

struct AgentCompletion(watch::Sender<Option<Result<Arc<Message>>>>);

impl Drop for AgentCompletion {
    fn drop(&mut self) {
        if self.0.borrow().is_none() {
            self.0.send_replace(Some(Err(Error::Join(
                "agent task dropped before completion".into(),
            ))));
        }
    }
}

struct ModelCallTerminal;

#[async_trait]
impl Terminal<ModelCall> for ModelCallTerminal {
    async fn run(&self, req: ModelCallReq) -> Result<Outcome> {
        let ModelCallReq { request, provider, cx } = req;
        let agent = cx.agent_id();
        let (call, attempt) = cx.next_attempt();
        let model = request.params.model.clone();
        cx.telemetry(ModelAttempt { agent, call, attempt, model });
        let events = cx.inner.events.clone();
        let on_delta = move |delta: Delta| {
            let event: Arc<dyn Event> = match delta {
                Delta::Text(text) => Arc::new(TextDelta { agent, call, text }),
                Delta::Thinking(text) => Arc::new(ThinkingDelta { agent, call, text }),
            };
            let _ = events.send(event);
        };

        let streamed = run_provider_stream(provider, request, cx.cancel_token(), on_delta).await;
        let (content, stop, usage) = match streamed {
            Err(e) if !matches!(e, Error::Cancelled) => {
                let error = e.to_string();
                cx.telemetry(ModelAttemptFailed { agent, call, attempt, error });
                return Err(e);
            }
            other => other?,
        };
        let message = Arc::new(Message { role: Role::Assistant, content });
        Ok(Outcome { message, stop, usage })
    }
}

struct ToolCallTerminal;

#[async_trait]
impl Terminal<ToolCall> for ToolCallTerminal {
    async fn run(&self, invoke: ToolInvoke) -> Result<crate::content::Content> {
        if !invoke.input.is_object() {
            return Err(Error::Tool(format!(
                "invalid tool arguments: expected a JSON object, got: {}",
                truncated_raw(&invoke.input)
            )));
        }
        let tool = invoke
            .tools
            .get(&invoke.name)
            .ok_or_else(|| Error::Tool(format!("unknown tool: {}", invoke.name)))?;
        tool.call(invoke.input, invoke.cx).await
    }
}

/// Raw text of a tool input for an error message, cut to a bounded length.
fn truncated_raw(input: &serde_json::Value) -> String {
    const MAX_CHARS: usize = 200;
    let raw = match input {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    match raw.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}...", &raw[..cut]),
        None => raw,
    }
}
