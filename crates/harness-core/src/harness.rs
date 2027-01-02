use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;

use crate::after::After;
use crate::agent::Agent;
use crate::error::Error;
use crate::error::Result;
use crate::executor::Executor;
use crate::executor::TokioExecutor;
use crate::foreign::Shared;
use crate::foreign::discard;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::journal::Record;
use crate::lineage::Lineage;
use crate::mailbox::Endpoint;
use crate::mailbox::InboxReservation;
use crate::middleware::ContextUpdate;
use crate::middleware::Layer;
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
use crate::watched::Signal;
use crate::watched::Watched;

pub(crate) struct RuntimeShared {
    pub(crate) spawn_mw: Vec<Layer<Spawn>>,
    pub(crate) model_mw: Vec<Layer<ModelCall>>,
    pub(crate) context_mw: Vec<Layer<ContextUpdate>>,
    pub(crate) tool_mw: Vec<Layer<ToolCall>>,
    pub(crate) spawn_terminal: Arc<dyn Terminal<Spawn>>,
    pub(crate) model_terminal: Arc<dyn Terminal<ModelCall>>,
    pub(crate) tool_terminal: Arc<dyn Terminal<ToolCall>>,
    pub(crate) events: Arc<EventBus>,
    pub(crate) live_agents: Arc<AtomicUsize>,
    /// Fired by a shutdown, so that no spawn chain under the runtime runs on.
    pub(crate) stopping: Signal,
    /// Replaced once shutdown has stopped every agent, so the runtime no longer holds the
    /// journal.
    journal: parking_lot::RwLock<Arc<dyn Journal>>,
    pub(crate) router: Arc<Router>,
    /// What a shutdown waits for.
    running: Watched<Count>,
    /// Set before anything is told of the shutdown. Every agent reads it before its kernel takes
    /// an input, so nothing a shutdown causes can reach an agent as another cause.
    shutting_down: AtomicBool,
    /// Set before that by a shutdown that waits for no tool call, and later by one whose grace
    /// period is over.
    forced: AtomicBool,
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

    /// Keep a shutdown waiting until what is returned is dropped. Fails with [`Error::ShutDown`]
    /// once one has begun.
    ///
    /// For an agent that is about to start, or a write about to be asked for. A caller's future
    /// is not to hold it across an await: nobody may poll that again.
    pub(crate) fn enter(self: &Arc<Self>) -> Result<Running> {
        self.running.with(|count| {
            if count.closed {
                return Err(Error::ShutDown);
            }
            count.running += 1;
            Ok(())
        })?;
        Ok(Running(self.clone()))
    }

    /// The same for a task of an agent, which may start another after a shutdown has begun.
    pub(crate) fn track(self: &Arc<Self>) -> Running {
        self.running.with(|count| count.running += 1);
        Running(self.clone())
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
        let journal = std::mem::replace(&mut *self.journal.write(), Arc::new(Released));
        discard(journal);
    }

    /// Close what outlives the runtime's agents, once they have stopped: every endpoint's inbox,
    /// the journal, and every subscription. Then end every shutdown.
    fn stopped(&self) {
        self.router.close_endpoints();
        self.release_journal();
        self.events.close();
        let mut after = After::default();
        self.running.change(&mut after, |count| count.over = true);
        after.run();
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// The shutdown that has begun, or is about to, stops also the calls that must finish.
    pub(crate) fn is_forced(&self) -> bool {
        self.forced.load(Ordering::SeqCst)
    }

    /// Stop every agent for a shutdown, also the calls that must finish if `force`.
    fn stop_agents(self: &Arc<Self>, force: bool) {
        // So that nothing is closed before every agent has been told.
        let _running = self.track();
        self.forced.fetch_or(force, Ordering::SeqCst);
        self.shutting_down.store(true, Ordering::SeqCst);
        self.running.with(|count| count.closed = true);
        self.router.shut_down();
        let mut after = After::default();
        self.stopping.fire(&mut after);
        after.run();
    }

    /// Wait until a shutdown has ended.
    async fn until_stopped(&self) {
        self.running.until(|count| count.over.then_some(())).await;
    }

    /// Count one more live agent until the returned reservation drops. Returns the count
    /// including this reservation.
    pub(crate) fn reserve_live(&self) -> (LiveReservation, usize) {
        let live = self.live_agents.fetch_add(1, Ordering::SeqCst) + 1;
        (LiveReservation { live_agents: self.live_agents.clone() }, live)
    }
}

/// How much of what a shutdown waits for there is.
#[derive(Default)]
struct Count {
    running: usize,
    /// A shutdown has begun.
    closed: bool,
    /// It has ended.
    over: bool,
}

/// Something a shutdown waits for: an agent that has started, a task of one, or a journal write.
/// Dropping the last once a shutdown has begun closes what outlives the agents, so it is never
/// dropped with a lock held.
pub(crate) struct Running(Arc<RuntimeShared>);

impl Drop for Running {
    fn drop(&mut self) {
        let last = self.0.running.with(|count| {
            count.running -= 1;
            count.closed && count.running == 0
        });
        if last {
            self.0.stopped();
        }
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
    /// What ends it. An agent that a `Harness` spawned or resumed runs under the runtime and
    /// reports [`Lifetime::Detached`].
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
/// ends every subscription, wherever the harness was dropped.
/// Call `shutdown` first, and keep the harness alive until its agents have finished.
pub struct Harness {
    pub(crate) shared: Arc<RuntimeShared>,
}

impl Harness {
    /// A builder that journals every agent's durable events to `journal`, with no middleware. Pass
    /// [`NoopJournal`](crate::NoopJournal) to journal nothing, so that nothing can be resumed.
    pub fn builder(journal: Arc<dyn Journal>) -> HarnessBuilder {
        HarnessBuilder {
            journal: Shared::new(journal),
            executor: Shared::new(Arc::new(TokioExecutor)),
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
    /// [`prompt`](crate::ResumeBuilder::prompt) or [`seed`](crate::ResumeBuilder::seed), and say
    /// with [`or_spawn`](crate::ResumeBuilder::or_spawn) what starts it if the journal does not
    /// hold it, then [`execute`](crate::ResumeBuilder::execute) it. A sub-agent resumed so runs on
    /// without its parent; [`Cx::resume`](crate::Cx::resume) resumes it under it.
    pub fn resume(&self, id: AgentId, agent: Agent) -> crate::spawn::ResumeBuilder<'_> {
        crate::spawn::ResumeBuilder::root(self, id, agent)
    }

    /// Abandon agent `id`, which does not run and whose last run
    /// [has work left](crate::LastRun::has_work_left), without running it: journal an
    /// `AgentFinished` for it whose error says it was abandoned, as for a sub-agent a crash
    /// orphaned that nothing will resume, or an agent that was cancelled for good. It then has no
    /// work left. Subscribers see the `AgentFinished`.
    ///
    /// Fails with [`Error::DuplicateAgent`] while `id` is registered in this runtime (the agent
    /// is running or its inbox is reserved), but waits for a start of it that was dropped before it
    /// journaled anything to be cleared away. Fails with [`Error::NotJournaled`] when the journal
    /// holds nothing for `id`, with [`Error::AlreadyFinished`] when it has no work left, and with
    /// [`Error::ShutDown`] once [`shutdown`](Self::shutdown) has been called.
    ///
    /// Fails with [`Error::Journal`] when reading the agent's records fails, which journals
    /// nothing, and when writing its `AgentFinished` fails, which may have journaled it. After
    /// either, abandon it again: `AlreadyFinished` then means that the write was kept, or that
    /// another runtime sharing the journal finished the agent first. Fails with
    /// [`Error::HeldElsewhere`], journaling nothing, when the journal refuses the write because
    /// another runtime runs the agent, as the SQLite journal does. Dropping the future once the
    /// write was asked for does not stop it, and `id` stays registered until it ends.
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
    /// Waits without a timeout for every agent that has started and every journal write already
    /// asked for. A policy must stop on cancellation; a journal append that never returns blocks
    /// shutdown, and so does a policy, tool or middleware of one of these agents that awaits it: it
    /// waits for itself, and neither returns. A spawn, resume or [`abandon`](Self::abandon) that
    /// has not come that far is not waited for, polled or not: it journals nothing and fails
    /// with [`Error::ShutDown`].
    ///
    /// Two futures of a caller's are waited for, so one that is kept and not polled blocks
    /// shutdown until it is dropped. That of [`Cx::invoke_tool`](crate::Cx::invoke_tool) runs its
    /// tool, and its agent finishes once the future has, also where the code that keeps it is
    /// outside the agent. That of an operation of a [`Session`](crate::Session) holds up the
    /// operations after it, and so a policy that awaits one of those.
    ///
    /// It stops every tool call at once, also one that must finish;
    /// [`shutdown_with_grace`](Self::shutdown_with_grace) gives those time.
    ///
    /// Shutdown is not a cancel: an agent it stops reports
    /// [`CancelCause::ShutDown`](crate::CancelCause::ShutDown) from
    /// [`Cx::cancel_cause`](crate::Cx::cancel_cause) and finishes with [`Error::ShutDown`] where
    /// it would have finished with [`Error::Cancelled`].
    pub async fn shutdown(&self) {
        self.shutdown_with_grace(Duration::ZERO).await;
    }

    /// Shut down as [`shutdown`](Self::shutdown) does, but give the tool calls that must finish
    /// ([`Tool::must_finish`](crate::Tool::must_finish)) up to `grace` to do so before they are
    /// stopped too. Everything else stops at once, a sub-agent that such a call waits for included,
    /// and this returns as soon as all has ended. The time runs on the harness's [`Executor`];
    /// [`Duration::MAX`] waits as long as the calls take.
    ///
    /// `grace` bounds only those calls. As for `shutdown`, a policy that does not stop or a journal
    /// append that never returns blocks this. It ends on time once this was polled, also if the
    /// future is dropped. A `shutdown`, or the drop of the harness, ends it at once.
    pub async fn shutdown_with_grace(&self, grace: Duration) {
        if grace.is_zero() {
            self.shared.stop_agents(true);
        } else {
            self.shared.stop_agents(false);
            let (shared, over) = (self.shared.clone(), self.shared.executor().sleep(grace));
            self.shared.executor().spawn(Box::pin(async move {
                tokio::select! {
                    biased;
                    () = shared.until_stopped() => {}
                    () = over => shared.stop_agents(true),
                }
            }));
        }
        self.shared.until_stopped().await;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.shared.stop_agents(true);
    }
}

/// Configures a [`Harness`].
pub struct HarnessBuilder {
    journal: Shared<dyn Journal>,
    executor: Shared<dyn Executor>,
    spawn_mw: Vec<Layer<Spawn>>,
    model_mw: Vec<Layer<ModelCall>>,
    context_mw: Vec<Layer<ContextUpdate>>,
    tool_mw: Vec<Layer<ToolCall>>,
}

impl HarnessBuilder {
    /// Wrap every agent's spawn chain in `m`. Earlier layers run outside later ones.
    pub fn layer_spawn(mut self, m: Arc<dyn Middleware<Spawn>>) -> Self {
        self.spawn_mw.push(Layer::new(m));
        self
    }

    /// Wrap every agent's model-call chain in `m`. Earlier layers run outside later ones.
    pub fn layer_model(mut self, m: Arc<dyn Middleware<ModelCall>>) -> Self {
        self.model_mw.push(Layer::new(m));
        self
    }

    /// Wrap every agent's context chain in `m`, run by `Session::build_request`. Earlier layers
    /// run outside later ones.
    pub fn layer_context(mut self, m: Arc<dyn Middleware<ContextUpdate>>) -> Self {
        self.context_mw.push(Layer::new(m));
        self
    }

    /// Wrap every agent's tool-call chain in `m`. Earlier layers run outside later ones.
    pub fn layer_tool(mut self, m: Arc<dyn Middleware<ToolCall>>) -> Self {
        self.tool_mw.push(Layer::new(m));
        self
    }

    /// Run the runtime's tasks and timers on `executor` rather than on Tokio.
    pub fn executor(mut self, executor: Arc<dyn Executor>) -> Self {
        self.executor = Shared::new(executor);
        self
    }

    /// Start the runtime. Unless it has another [`executor`](Self::executor), its futures must be
    /// polled in a Tokio runtime; see [`TokioExecutor`].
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
            stopping: Signal::default(),
            journal: parking_lot::RwLock::new(self.journal.into_inner()),
            router: Arc::new(Router::new(self.executor)),
            running: Watched::default(),
            shutting_down: AtomicBool::new(false),
            forced: AtomicBool::new(false),
        });

        Harness { shared }
    }
}
