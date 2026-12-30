use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::agent::Agent;
use crate::error::Error;
use crate::error::Result;
use crate::executor::Executor;
use crate::executor::TokioExecutor;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::journal::Record;
use crate::lineage::Lineage;
use crate::mailbox::Endpoint;
use crate::mailbox::InboxReservation;
use crate::middleware::ContextUpdate;
use crate::middleware::Middleware;
use crate::middleware::ModelCall;
use crate::middleware::Spawn;
use crate::middleware::Terminal;
use crate::middleware::ToolCall;
use crate::router::Router;
use crate::spawn::Lifetime;
use crate::subscription::Event;
use crate::subscription::EventBus;
use crate::subscription::Events;
use crate::terminal::ModelCallTerminal;
use crate::terminal::SpawnTerminal;
use crate::terminal::ToolCallTerminal;

pub(crate) struct RuntimeShared {
    pub(crate) spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    pub(crate) context_mw: Vec<Arc<dyn Middleware<ContextUpdate>>>,
    pub(crate) tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
    pub(crate) spawn_terminal: Arc<dyn Terminal<Spawn>>,
    pub(crate) model_terminal: Arc<dyn Terminal<ModelCall>>,
    pub(crate) tool_terminal: Arc<dyn Terminal<ToolCall>>,
    pub(crate) events: Arc<EventBus>,
    pub(crate) live_agents: Arc<AtomicUsize>,
    /// Cancelled by a shutdown, so that no spawn chain under the runtime runs on.
    pub(crate) stopping: CancellationToken,
    /// Replaced once shutdown has stopped every agent, so the runtime no longer holds the
    /// journal.
    journal: parking_lot::RwLock<Arc<dyn Journal>>,
    pub(crate) router: Arc<Router>,
    /// The tasks of every agent, and the spawns in progress, which a shutdown waits for.
    pub(crate) tasks: TaskTracker,
    /// Set before anything is told of the shutdown. Every agent reads it before its kernel takes
    /// an input, so nothing a shutdown causes can reach an agent as another cause.
    shutting_down: AtomicBool,
}

impl RuntimeShared {
    pub(crate) fn reserve_inbox(self: &Arc<Self>) -> InboxReservation {
        InboxReservation::new(self, AgentId::new()).expect("a fresh id is never registered")
    }

    pub(crate) fn reserve_inbox_at(self: &Arc<Self>, id: AgentId) -> Result<InboxReservation> {
        if self.is_shutting_down() {
            return Err(Error::ShutDown);
        }
        InboxReservation::new(self, id)
    }

    /// Keep a shutdown waiting until the token is dropped. Fails with [`Error::ShutDown`] once one
    /// has begun.
    pub(crate) fn enter(&self) -> Result<TaskTrackerToken> {
        // Both use one atomic, so a shutdown either waits for the token or is seen here.
        let running = self.tasks.token();
        if self.tasks.is_closed() { Err(Error::ShutDown) } else { Ok(running) }
    }

    /// What the runtime's tasks run on.
    pub(crate) fn executor(&self) -> &Arc<dyn Executor> {
        &self.router.executor
    }

    pub(crate) fn journal(&self) -> Arc<dyn Journal> {
        self.journal.read().clone()
    }

    /// Drop the runtime's reference to its journal, once no agent can write to it. Anything
    /// that still tries fails with [`Error::ShutDown`].
    fn release_journal(&self) {
        *self.journal.write() = Arc::new(Released);
    }

    /// Close what outlives the runtime's agents, once they have stopped: every endpoint's inbox,
    /// the journal, and every subscription.
    fn stopped(&self) {
        self.router.close_endpoints();
        self.release_journal();
        self.events.close();
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Count one more live agent until the returned reservation drops. Returns the count
    /// including this reservation.
    pub(crate) fn reserve_live(&self) -> (LiveReservation, usize) {
        let live = self.live_agents.fetch_add(1, Ordering::SeqCst) + 1;
        (LiveReservation { live_agents: self.live_agents.clone() }, live)
    }
}

/// A running agent of this runtime, as [`Harness::live_agents`] saw it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct LiveAgent {
    /// Its id.
    pub id: AgentId,
    /// Its [`name`](Agent::name), if it has one.
    pub name: Option<String>,
    /// Its ancestors, nearest first; [`Lineage::parent`] is its parent.
    pub lineage: Lineage,
    /// What ends it. A root agent and a resumed agent run under the runtime and report
    /// [`Lifetime::Detached`].
    pub lifetime: Lifetime,
    /// Whether its policy is waiting for input: blocked in
    /// [`Session::recv`](crate::Session::recv) or its own
    /// [`Cx::wait_for_delivery`](crate::Cx::wait_for_delivery). An
    /// [`interrupt`](crate::AgentHandle::interrupt) does nothing then, unless its inbox is closed.
    pub waiting_for_input: bool,
}

/// The journal of a runtime that has shut down: it refuses everything.
struct Released;

#[async_trait]
impl Journal for Released {
    async fn append(&self, _events: &[Arc<Event>]) -> Result<()> {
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

/// The runtime: spawns agents, routes their deliveries, journals their durable events, and fans
/// events out to subscriptions. Build one with [`Harness::builder`].
///
/// Its agents live only as long as it does. Dropping it stops them as
/// [`shutdown`](Self::shutdown) does, so an agent's [`join`](crate::AgentHandle::join) returns
/// [`Error::ShutDown`], but without waiting for them: their `AgentFinished` events may be lost.
/// Once they have stopped, the runtime closes every endpoint's inbox, releases the journal, and
/// ends every subscription.
/// Call `shutdown` first, and keep the harness alive until its agents have finished.
pub struct Harness {
    pub(crate) shared: Arc<RuntimeShared>,
}

impl Harness {
    /// A builder that journals every agent's durable events to `journal`, with no middleware. Pass
    /// [`NoopJournal`](crate::NoopJournal) to journal nothing, so that nothing can be resumed.
    pub fn builder(journal: Arc<dyn Journal>) -> HarnessBuilder {
        HarnessBuilder {
            journal,
            executor: Arc::new(TokioExecutor),
            spawn_mw: Vec::new(),
            model_mw: Vec::new(),
            context_mw: Vec::new(),
            tool_mw: Vec::new(),
        }
    }

    /// Begin spawning a root agent. Configure the returned builder with
    /// [`prompt`](crate::SpawnBuilder::prompt), [`seed`](crate::SpawnBuilder::seed), or
    /// [`inbox`](crate::SpawnBuilder::inbox), then [`execute`](crate::SpawnBuilder::execute) it.
    pub fn spawn(&self, agent: Agent) -> crate::spawn::SpawnBuilder<'_> {
        crate::spawn::SpawnBuilder::root(self, agent)
    }

    /// Begin resuming agent `id` from the journal as `agent`; see
    /// [`ResumeBuilder`](crate::ResumeBuilder). Give it new input with
    /// [`prompt`](crate::ResumeBuilder::prompt) or [`seed`](crate::ResumeBuilder::seed), then
    /// [`execute`](crate::ResumeBuilder::execute) it.
    pub fn resume(&self, id: AgentId, agent: Agent) -> crate::spawn::ResumeBuilder<'_> {
        crate::spawn::ResumeBuilder::new(self, id, agent)
    }

    /// Abandon agent `id`, open in the journal but not running, without running it: journal an
    /// `AgentFinished` for it whose error says it was abandoned, as for a sub-agent a crash
    /// orphaned that nothing will resume. An agent is open when [`is_open`](crate::is_open) holds
    /// for its records. Subscribers see the `AgentFinished`.
    ///
    /// Fails with [`Error::DuplicateAgent`] while `id` is registered in this runtime (the agent
    /// is running or its inbox is reserved), with [`Error::NotJournaled`] when the journal
    /// holds nothing for `id`, with [`Error::AlreadyFinished`] when the agent is not open, and with
    /// [`Error::ShutDown`] once [`shutdown`](Self::shutdown) has been called. With a journal
    /// several runtimes share, it fails with [`Error::Journal`] when the journal refuses to finish
    /// an agent another runtime holds, or has finished since this read the agent's records, as the
    /// SQLite journal does. Dropping the future once the write was asked for does not stop it, and
    /// `id` stays registered until it ends.
    pub async fn abandon(&self, id: AgentId) -> Result<()> {
        crate::spawn::abandon(&self.shared, id).await
    }

    /// The agents running in this runtime, sorted by id. An agent is listed, and can be
    /// reached by its id, by the time its spawn or resume returns, until its `AgentFinished` is
    /// journaled. A subscriber may see its `AgentSpawned` before. The list is a snapshot: an agent
    /// may finish, or start or stop waiting for input, as soon as it is returned. A
    /// [`Cx::for_test`](crate::Cx::for_test) agent is listed too.
    pub fn live_agents(&self) -> Vec<LiveAgent> {
        self.shared.router.live_agents()
    }

    /// Reserve an inbox under a fresh id for an agent about to be spawned. See
    /// [`InboxReservation`].
    pub fn reserve_inbox(&self) -> InboxReservation {
        self.shared.reserve_inbox()
    }

    /// Reserve an inbox under `id` for an agent about to be spawned, as
    /// [`reserve_inbox`](Self::reserve_inbox) does under a fresh id. Spawning into it journals a
    /// new agent at `id`, which fails with [`Error::AlreadyJournaled`] when the journal already
    /// holds records of `id`; see [`Journal::append`]. Fails with [`Error::DuplicateAgent`]
    /// while `id` is registered in this runtime, and with [`Error::ShutDown`] once
    /// [`shutdown`](Self::shutdown) has been called.
    pub fn reserve_inbox_at(&self, id: AgentId) -> Result<InboxReservation> {
        self.shared.reserve_inbox_at(id)
    }

    /// Register an [`Endpoint`] under a fresh id, for code outside any agent to receive
    /// deliveries, send, make requests, reply, close inboxes, cancel agents, and interrupt them.
    /// Once [`shutdown`](Self::shutdown) has been called, its inbox starts closed.
    pub fn endpoint(&self) -> Endpoint {
        let endpoint = Endpoint::new(self.shared.router.clone());
        if self.shared.is_shutting_down() {
            endpoint.close();
        }
        endpoint
    }

    /// A subscription to every event emitted from now on; see [`Events`]. It queues up to
    /// `capacity` events before it misses one and is sent a [`Lagged`](crate::event::Lagged).
    /// Subscribe before spawning to see an agent's whole life. After
    /// [`shutdown`](Self::shutdown) it has already ended.
    pub fn subscribe(&self, capacity: NonZeroUsize) -> Events {
        self.shared.events.subscribe(capacity)
    }

    /// Cancel every agent and wait for each to finish, so its `AgentFinished` is journaled and
    /// queued for every subscription, then close every [`Endpoint`]'s inbox, so its
    /// [`recv`](Endpoint::recv) returns what agents sent it and then fails with
    /// [`Error::Closed`], drop the runtime's reference to the journal, so it can be reopened
    /// once no other code holds it, and end every subscription. A subscription still
    /// yields the events queued for it before it ends; shutdown does not wait for subscribers to
    /// receive them, so a program that must handle the last events awaits its consumer after
    /// shutdown. Spawning afterwards fails with [`Error::ShutDown`]. Idempotent and cancel-safe:
    /// concurrent or retried calls all wait for the agents to finish.
    ///
    /// Waits without a timeout for admitted journal writes and every agent's policy to return. A
    /// policy must stop on cancellation; a journal append that never returns blocks shutdown.
    ///
    /// Shutdown is not a cancel: an agent it stops reports
    /// [`CancelCause::ShutDown`](crate::CancelCause::ShutDown) from
    /// [`Cx::cancel_cause`](crate::Cx::cancel_cause) and finishes with [`Error::ShutDown`] where
    /// it would have finished with [`Error::Cancelled`].
    pub async fn shutdown(&self) {
        self.stop_agents();
        self.shared.tasks.wait().await;
        self.shared.stopped();
    }

    fn stop_agents(&self) {
        self.shared.shutting_down.store(true, Ordering::SeqCst);
        self.shared.tasks.close();
        self.shared.router.shut_down();
        self.shared.stopping.cancel();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop_agents();
        if self.shared.executor().can_spawn() {
            let shared = self.shared.clone();
            self.shared.executor().spawn(Box::pin(async move {
                shared.tasks.wait().await;
                shared.stopped();
            }));
        } else if self.shared.tasks.is_empty() {
            self.shared.stopped();
        }
    }
}

/// Configures a [`Harness`].
pub struct HarnessBuilder {
    journal: Arc<dyn Journal>,
    executor: Arc<dyn Executor>,
    spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    context_mw: Vec<Arc<dyn Middleware<ContextUpdate>>>,
    tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
}

impl HarnessBuilder {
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

    /// Run the runtime's tasks and timers on `executor` rather than on Tokio.
    pub fn executor(mut self, executor: Arc<dyn Executor>) -> Self {
        self.executor = executor;
        self
    }

    /// Start the runtime. Must be called within a Tokio runtime, unless it has another
    /// [`executor`](Self::executor).
    pub fn build(self) -> Harness {
        let model_mw = self.model_mw;
        let spawn_mw = self.spawn_mw;

        let live_agents = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(EventBus::new());

        let shared = Arc::new(RuntimeShared {
            spawn_mw,
            model_mw,
            context_mw: self.context_mw,
            tool_mw: self.tool_mw,
            spawn_terminal: Arc::new(SpawnTerminal),
            model_terminal: Arc::new(ModelCallTerminal),
            tool_terminal: Arc::new(ToolCallTerminal),
            events,
            live_agents,
            stopping: CancellationToken::new(),
            journal: parking_lot::RwLock::new(self.journal),
            router: Arc::new(Router::new(self.executor)),
            tasks: TaskTracker::new(),
            shutting_down: AtomicBool::new(false),
        });

        Harness { shared }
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
