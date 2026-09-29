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
use crate::event::TextDelta;
use crate::event_bus::EventBus;
use crate::event_bus::Observer;
use crate::event_bus::ObserverQueue;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::journal::NoopJournal;
use crate::mailbox::Address;
use crate::mailbox::Delivery;
use crate::mailbox::InboxShared;
use crate::mailbox::Mailbox;
use crate::mailbox::Signal;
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
use crate::provider::ModelParams;
use crate::provider::Provider;
use crate::router::LocalRouter;
use crate::router::Router;
use crate::session::HistorySnapshot;
use crate::session::Session;
use crate::session::panic_message;
use crate::session::run_provider_stream;
use crate::tool::ToolSet;

pub(crate) struct RuntimeShared {
    pub(crate) spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    pub(crate) tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    pub(crate) spawn_terminal: Arc<dyn Terminal<Spawn>>,
    pub(crate) model_terminal: Arc<dyn Terminal<ModelCall>>,
    pub(crate) tool_terminal: Arc<dyn Terminal<ToolCall>>,
    pub(crate) extensions: Extensions,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    pub(crate) broadcast: tokio::sync::broadcast::Sender<Arc<dyn Event>>,
    pub(crate) live_agents: Arc<AtomicUsize>,
    pub(crate) config: Arc<RuntimeConfig>,
    /// Every agent's scope descends from it, except those spawned under a caller's scope, which
    /// are linked to it by `cancel_on_shutdown`. Shutdown cancels its token without marking it.
    pub(crate) root: CancelScope,
    pub(crate) journal: Arc<dyn Journal>,
    pub(crate) router: Arc<dyn Router>,
    /// Every running agent's task, so shutdown can wait for them to finish.
    pub(crate) tasks: TaskTracker,
    pub(crate) shutting_down: AtomicBool,
}

impl RuntimeShared {
    pub(crate) fn mailbox(&self) -> Result<Mailbox> {
        Mailbox::reserve(self.router.clone())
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

/// The single path for one agent's durable events. Each write holds the agent's lock from the
/// journal append through the hand-off to observers, so the journal and every observer see the
/// agent's events in the same order even when its tools record concurrently.
pub(crate) struct Writer {
    /// The agent's `AgentFinished` has been written; nothing more is.
    finished: Arc<tokio::sync::Mutex<bool>>,
}

impl Writer {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { finished: Arc::new(tokio::sync::Mutex::new(false)) })
    }

    /// Journal durable `events`, then emit them to observers. Fails with [`Error::Closed`] once
    /// the agent has finished; any journal failure is an [`Error::Journal`].
    pub(crate) async fn record(
        &self,
        rt: &RuntimeShared,
        events: Vec<Arc<dyn Event>>,
    ) -> Result<()> {
        self.write(rt, events, false).await
    }

    /// Record the agent's `AgentFinished`. Every later write fails with [`Error::Closed`], even if
    /// this one fails.
    async fn finish(&self, rt: &RuntimeShared, finished: AgentFinished) -> Result<()> {
        self.write(rt, vec![Arc::new(finished)], true).await
    }

    async fn write(
        &self,
        rt: &RuntimeShared,
        events: Vec<Arc<dyn Event>>,
        last: bool,
    ) -> Result<()> {
        let mut finished = self.finished.clone().lock_owned().await;
        if *finished {
            return Err(Error::Closed);
        }
        *finished = last;
        let journal = rt.journal.clone();
        let observers = rt.events.clone();
        // Runs to completion even if the caller is dropped, so an event that reaches the journal
        // always reaches observers too, and the lock is held until it has.
        let write = tokio::spawn(async move {
            let _finished = finished;
            journal.append(&events).await.map_err(|e| match e {
                Error::Journal(_) => e,
                other => Error::Journal(other.to_string()),
            })?;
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
    pub fn mailbox(&self) -> Result<Mailbox> {
        self.shared.mailbox()
    }

    /// Reserve an inbox under `id`, chosen by the caller, for an agent about to be spawned. Fails
    /// with [`Error::DuplicateAgent`] if `id` is already routed.
    ///
    /// A fresh spawn into this mailbox fails with [`Error::InvalidSpawn`] if the journal already
    /// holds records for `id`, so an id is never reused for a second agent.
    pub fn reserve(&self, id: AgentId) -> Result<Mailbox> {
        Mailbox::adopt(self.shared.router.clone(), id)
    }

    /// The address of agent `id`, routed through this runtime's router.
    pub fn address_of(&self, id: AgentId) -> Address {
        self.shared.address_of(id)
    }

    /// Send `content` to `to` from outside any agent; the delivery's `from` is `None`.
    pub async fn send(&self, to: &Address, content: Content) -> Result<()> {
        to.send(Signal::Deliver(Delivery::new(None, content, None, None))).await
    }

    /// A receiver of every event emitted from now on. A receiver that falls
    /// [`RuntimeConfig::broadcast_capacity`] events behind lags and skips the oldest.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<dyn Event>> {
        self.shared.broadcast.subscribe()
    }

    /// Cancel every agent and wait for each to finish, so its `AgentFinished` is journaled. Then
    /// deliver every event already emitted to observers and wait for each observer to process
    /// its queue. Spawning afterwards fails with [`Error::ShutDown`]. Idempotent.
    ///
    /// Waits without a timeout for every agent's policy to return and for every observer to drain
    /// its queue, so a policy must stop on cancellation and an observer that never returns from
    /// [`Observer::observe`] blocks shutdown.
    ///
    /// Shutdown is not a cancel: an agent it stops reports [`CancelCause::ShutDown`] from
    /// [`Cx::cancel_cause`] and finishes with [`Error::ShutDown`] where it would have finished
    /// with [`Error::Cancelled`].
    pub async fn shutdown(&self) {
        self.shared.shutting_down.store(true, Ordering::SeqCst);
        self.shared.root.token.cancel();
        self.shared.tasks.close();
        self.shared.tasks.wait().await;
        self.bus_stop.cancel();
        let bus = self.bus.lock().take();
        if let Some(bus) = bus {
            let _ = bus.await;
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
    tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    config: RuntimeConfig,
    router: Option<Arc<dyn Router>>,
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
            tool_mw: Vec::new(),
            config: RuntimeConfig::default(),
            router: None,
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

    /// Replace the default [`LocalRouter`].
    pub fn router(mut self, r: Arc<dyn Router>) -> Self {
        self.router = Some(r);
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
        let bus = EventBus { observers, broadcast: broadcast.clone(), stop: bus_stop.clone() };
        let bus = tokio::spawn(bus.run(events_rx));

        let shared = Arc::new(RuntimeShared {
            spawn_mw,
            model_mw,
            tool_mw: self.tool_mw,
            spawn_terminal: Arc::new(SpawnTerminal),
            model_terminal: Arc::new(ModelCallTerminal),
            tool_terminal: Arc::new(ToolCallTerminal),
            extensions: self.extensions,
            events: events_tx,
            broadcast,
            live_agents,
            config,
            root: CancelScope::new(),
            journal: self.journal.unwrap_or_else(|| Arc::new(NoopJournal)),
            router: self.router.unwrap_or_else(|| Arc::new(LocalRouter::new())),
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

/// What to spawn: a provider, a policy, tools, per-agent middleware, and model params.
#[derive(Clone)]
pub struct Agent {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) tools: Vec<Arc<dyn crate::tool::Tool>>,
    pub(crate) spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    pub(crate) tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    pub(crate) policy: Arc<dyn Policy>,
    pub(crate) params: ModelParams,
}

impl Agent {
    /// An agent with no tools, no middleware, and default params.
    pub fn new(provider: Arc<dyn Provider>, policy: Arc<dyn Policy>) -> Self {
        Self {
            provider,
            tools: Vec::new(),
            spawn_mw: Vec::new(),
            model_mw: Vec::new(),
            tool_mw: Vec::new(),
            policy,
            params: ModelParams::default(),
        }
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

    /// Replace the agent's policy with `f` applied to it, for example to wrap it. Lets spawn
    /// middleware change how an agent runs through [`SpawnReq::agent`](crate::SpawnReq::agent).
    pub fn map_policy(mut self, f: impl FnOnce(Arc<dyn Policy>) -> Arc<dyn Policy>) -> Self {
        self.policy = f(self.policy);
        self
    }
}

/// A spawned agent.
///
/// Dropping the handle, or calling [`close`](Self::close), closes the agent's inbox: the agent
/// still receives the signals already queued, then [`Session::next_signal`] fails with
/// [`Error::Closed`], so a policy that waits on its inbox exits. Further sends fail with
/// [`Error::Closed`]; replies to the agent's in-flight [`Cx::request`]s still arrive. Use
/// [`detach`](Self::detach) to let the agent keep running and receiving signals without a handle.
pub struct AgentHandle {
    id: AgentId,
    scope: CancelScope,
    address: Address,
    inbox: Option<InboxCloser>,
    snapshot_rx: watch::Receiver<HistorySnapshot>,
    join: JoinHandle<Result<Arc<Message>>>,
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

    /// The agent's latest history.
    pub fn snapshot(&self) -> Arc<HistorySnapshot> {
        Arc::new(self.snapshot_rx.borrow().clone())
    }

    /// Close the agent's inbox, as dropping the handle does.
    pub fn close(&self) {
        if let Some(inbox) = &self.inbox {
            inbox.0.close();
        }
    }

    /// Wait for the agent to finish and return its policy's result.
    ///
    /// Joining leaves the inbox open, so agents can keep messaging each other while they are
    /// joined. An agent whose policy runs until its inbox closes, such as one serving deliveries,
    /// finishes only after [`close`](Self::close), an interrupt, or cancellation.
    pub async fn join(mut self) -> Result<Arc<Message>> {
        (&mut self.join).await.map_err(|e| Error::Join(e.to_string()))?
    }

    /// Release the handle without closing the agent's inbox. The agent runs until its policy
    /// returns; reach it through its address.
    pub fn detach(mut self) {
        self.inbox = None;
    }
}

impl Drop for AgentHandle {
    fn drop(&mut self) {
        if let Some(inbox) = self.inbox.take() {
            inbox.0.close();
        }
    }
}

/// Close-only access to an agent's inbox.
struct InboxCloser(Arc<InboxShared>);

/// Takes a running agent off the network when dropped: removes its route, then closes its
/// inbox, so a send after the agent finishes consistently fails with [`Error::UnknownAgent`].
struct Running {
    id: AgentId,
    inbox: Arc<InboxShared>,
    router: Arc<dyn Router>,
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
        let Agent { provider, tools, spawn_mw: _, model_mw, tool_mw, policy, params } = req.agent;

        let shared = req.runtime;
        if shared.tasks.is_closed() {
            return Err(Error::ShutDown);
        }
        let tools = Arc::new(ToolSet::new(tools));

        let scope = req.parent_scope.child();
        let done = CancellationToken::new();
        let running_guard = done.clone().drop_guard();
        if req.outside_root {
            cancel_on_shutdown(&shared, scope.token(), done);
        }
        let mailbox = match req.inbox {
            Some(mailbox) => mailbox,
            None => shared.mailbox()?,
        };
        let address = mailbox.address();
        let (child_id, inbox, router) = mailbox.into_parts();
        let running = Running { id: child_id, inbox: inbox.shared().clone(), router };
        let live = req.reservation;
        let (snap_tx, snap_rx) = watch::channel(HistorySnapshot { messages: Vec::new(), turn: 0 });

        let is_resumed = req.resumed.is_some();
        let resumed = req.resumed.unwrap_or_default();
        let turn = resumed.iter().filter(|m| m.role == Role::Assistant).count() as u32;
        let writer = Writer::new();
        let child_cx = Cx::for_agent(
            child_id,
            req.lineage.clone(),
            turn,
            scope.clone(),
            shared.clone(),
            inbox.shared().clone(),
            writer.clone(),
        );
        let closer = InboxCloser(inbox.shared().clone());
        let agent_cx = child_cx.clone();

        let spawned: Arc<dyn Event> = Arc::new(AgentSpawned {
            agent: child_id,
            lineage: req.lineage,
            policy: std::any::type_name_of_val(&*policy).to_string(),
            resumed: is_resumed,
        });
        let appended: Vec<Arc<Message>> = req.repair.into_iter().chain(req.seed).collect();
        let appended_events = appended.iter().map(|m| {
            Arc::new(MessageAppended { agent: child_id, message: m.clone() }) as Arc<dyn Event>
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
            model_chain: compose(&shared.model_mw, &model_mw, shared.model_terminal.clone()),
            tool_chain: compose(&shared.tool_mw, &tool_mw, shared.tool_terminal.clone()),
            history,
            inbox,
            snapshot_tx: snap_tx,
            config: shared.config.clone(),
        };

        let join = shared.tasks.spawn({
            let shared = shared.clone();
            async move {
                let _running_guard = running_guard;
                let result = AssertUnwindSafe(policy.run(session))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|panic| {
                        Err(Error::Join(format!("policy panicked: {}", panic_message(&panic))))
                    });
                drop(running);
                let cause = agent_cx.cancel_cause();
                let result = match result {
                    Err(Error::Cancelled) if cause == Some(CancelCause::ShutDown) => {
                        Err(Error::ShutDown)
                    }
                    other => other,
                };
                let result = finish(&shared, &writer, child_id, cause, result).await;
                drop(live);
                result
            }
        });

        Ok(AgentHandle {
            id: child_id,
            scope,
            address,
            inbox: Some(closer),
            snapshot_rx: snap_rx,
            join,
        })
    }
}

/// Cancel `cancel` when the runtime shuts down, for an agent whose token may not descend from the
/// runtime's root. Stops watching once the agent is cancelled or `done` fires.
fn cancel_on_shutdown(shared: &RuntimeShared, cancel: CancellationToken, done: CancellationToken) {
    let root = shared.root.token();
    tokio::spawn(async move {
        // A shutdown that has begun is never missed, even if the agent finished meanwhile.
        tokio::select! {
            biased;
            _ = root.cancelled() => cancel.cancel(),
            _ = cancel.cancelled() => {}
            _ = done.cancelled() => {}
        }
    });
}

/// Journal the agent's `AgentFinished`. A failed write replaces the agent's result.
async fn finish(
    shared: &RuntimeShared,
    writer: &Writer,
    agent: AgentId,
    cancel_cause: Option<CancelCause>,
    result: Result<Arc<Message>>,
) -> Result<Arc<Message>> {
    let message = result.as_ref().ok().cloned();
    let error = result.as_ref().err().map(|e| e.to_string());
    let finished = AgentFinished { agent, message, error: error.clone(), cancel_cause };
    match writer.finish(shared, finished).await {
        Ok(()) => result,
        Err(Error::Journal(e)) => Err(Error::Journal(match error {
            Some(agent_error) => format!("{e} (the agent had failed: {agent_error})"),
            None => e,
        })),
        Err(e) => Err(e),
    }
}

struct ModelCallTerminal;

#[async_trait]
impl Terminal<ModelCall> for ModelCallTerminal {
    async fn run(&self, req: ModelCallReq) -> Result<Outcome> {
        let ModelCallReq { request, provider, cx } = req;
        let events = cx.inner.events.clone();
        let agent_id = cx.agent_id();
        let on_text = move |t: String| {
            let _ = events.send(Arc::new(TextDelta { agent: agent_id, text: t }) as Arc<dyn Event>);
        };

        let (content, stop, usage) =
            run_provider_stream(provider, request, cx.cancel_token(), on_text).await?;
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
