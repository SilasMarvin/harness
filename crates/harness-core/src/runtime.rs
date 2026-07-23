use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::agent_ref::AgentRef;
use crate::cancel::CancelToken;
use crate::config::RuntimeConfig;
use crate::content::Message;
use crate::context::Cx;
use crate::context::Extensions;
use crate::error::CancelReason;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::AgentSpawned;
use crate::event::Event;
use crate::event::MessageAppended;
use crate::event::ReasoningDelta;
use crate::event::TextDelta;
use crate::event_bus::EventBus;
use crate::event_bus::ObserverEntry;
use crate::event_bus::ObserverQueue;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::mailbox::Address;
use crate::middleware::BoundaryMiddleware;
use crate::middleware::BoundaryTerminal;
use crate::middleware::InLoopMiddleware;
use crate::middleware::ModelCall;
use crate::middleware::Outcome;
use crate::middleware::Spawn;
use crate::middleware::SpawnReq;
use crate::middleware::Terminal;
use crate::middleware::ToolCall;
use crate::middleware::ToolInvoke;
use crate::policy::Policy;
use crate::provider::ModelParams;
use crate::provider::Provider;
use crate::provider::Request;
use crate::session::HistorySnapshot;
use crate::session::Session;
use crate::session::extract_tool_uses;
use crate::session::run_provider_stream;
use crate::tool::ToolSet;

pub struct RuntimeShared {
    pub(crate) spawn_mw: Arc<[Arc<dyn BoundaryMiddleware<Spawn>>]>,
    pub(crate) model_mw: Arc<[Arc<dyn InLoopMiddleware<ModelCall>>]>,
    pub(crate) tool_mw: Arc<[Arc<dyn InLoopMiddleware<ToolCall>>]>,
    pub(crate) spawn_terminal: Arc<dyn BoundaryTerminal<Spawn>>,
    pub(crate) model_terminal: Arc<dyn Terminal<ModelCall>>,
    pub(crate) tool_terminal: Arc<dyn Terminal<ToolCall>>,
    pub(crate) extensions: Extensions,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    /// Single bus-allocated broadcast channel. Carries the
    /// [`crate::event_envelope::ObservedEvent`] envelope — every
    /// consumer subscribes via [`Harness::subscribe`] and dereferences
    /// `ObservedEvent::event` to reach the underlying `Arc<dyn Event>`.
    pub(crate) envelope_broadcast:
        tokio::sync::broadcast::Sender<Arc<crate::event_envelope::ObservedEvent>>,
    pub(crate) live_agents: Arc<AtomicUsize>,
    pub(crate) agents: parking_lot::Mutex<HashMap<AgentId, AgentRef>>,
    pub(crate) config: Arc<RuntimeConfig>,
    pub(crate) cancel_root: CancelToken,
    pub(crate) journal: Option<Arc<dyn Journal>>,
    /// Observer entries owned by the runtime. Each entry pairs an
    /// observer queue with the [`JoinHandle`] of the task that drains
    /// it; the runtime exposes these via [`Harness::take_observer_tasks`]
    /// and joins them in [`Harness::shutdown_observers`].
    pub(crate) observers: parking_lot::Mutex<Vec<ObserverEntry>>,
}

/// Result of [`Harness::shutdown_observers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownObserverResult {
    /// Number of observer task [`JoinHandle`]s that resolved within
    /// the deadline.
    pub joined: usize,
    /// Number of observer task [`JoinHandle`]s that did not resolve
    /// within the deadline.
    pub remaining: usize,
    /// True when the dispatch task finished before its portion of the
    /// deadline elapsed. The bus closes observer queues during its
    /// shutdown path; if the dispatch task did not finish in time the
    /// shutdown helper closes the queues itself before joining.
    pub dispatch_finished: bool,
}

pub struct Harness {
    pub(crate) shared: Arc<RuntimeShared>,
    dispatch: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Clone for Harness {
    fn clone(&self) -> Self {
        // The clone shares the runtime's live-agent state (via `Arc<RuntimeShared>`)
        // but gets a fresh dispatch handle. Calling `shutdown` on the clone is a
        // no-op for waiting on the dispatch task — only the original handle awaits
        // it. This is sufficient for peers (e.g. the frontend bridge) that only
        // need to query live agents.
        Self { shared: self.shared.clone(), dispatch: std::sync::Mutex::new(None) }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Cancel the runtime's cancellation token so the bus exits its
        // recv loop, which in turn closes every observer queue. The
        // observer tasks wake from `permits.acquire()` and exit. We
        // cannot await the join handles from `Drop`; callers that need
        // to observe completion must call [`Harness::shutdown_observers`]
        // or [`Harness::take_observer_tasks`] before dropping.
        //
        // Only the original `Harness::build()` instance owns the
        // dispatch handle; clones produced by [`Harness::clone`] hold
        // `Mutex::new(None)`. Cancelling on every drop would silently
        // kill in-flight work when a non-owning clone is dropped (e.g.
        // the `Arc<Harness>` clone retained by `TuiBuilder::build` when
        // `tokio::time::timeout(tui.run())` returns `Err(Elapsed)`).
        // Only cancel when the dropped clone actually owns the dispatch
        // handle.
        if self.dispatch.lock().unwrap().is_some() {
            // Stamp the shared root_reason before firing so any agent
            // that observes its token afterwards (or any agent
            // spawned concurrently and looking up the reason) sees
            // `OwnerDropped` rather than the default
            // `UserRequested`.
            self.shared.cancel_root.stamp_root_reason(CancelReason::OwnerDropped);
            self.shared.cancel_root.cancel_with(CancelReason::OwnerDropped);
        }
    }
}

impl Harness {
    pub fn builder() -> HarnessBuilder {
        HarnessBuilder::new()
    }

    /// Begin spawning an agent. Returns a builder that must be
    /// configured with at least one of `.prompt(...)`,
    /// `.history(...)`, or `.resume_from(...)` before `.execute()`.
    pub fn spawn(&self, agent: Agent) -> crate::spawn::Spawn<'_, Self> {
        crate::spawn::Spawn::new(self, agent)
    }

    /// Replay the journal for `id` and spawn a new agent whose
    /// history is the projected `MessageAppended` events.
    /// Convenience for `self.spawn(agent).resume_from(id).execute()`.
    /// Requires a `Journal` to be installed via
    /// `HarnessBuilder::journal(...)`.
    pub async fn resume(&self, agent: Agent, id: AgentId) -> Result<AgentHandle> {
        self.spawn(agent).resume_from(id).execute().await
    }

    /// Subscribe to the bus's [`ObservedEvent`] envelope channel. The
    /// returned receiver carries the bus-allocated [`Sequence`] for
    /// every dispatched event; it is identical to the `Record::seq`
    /// persisted by the bus at the same instant. Two consumers on the
    /// same `Arc<Harness>` see the same `Sequence` for the same
    /// dispatched event because both receive the same envelope.
    ///
    /// Dereference [`crate::event_envelope::ObservedEvent::event`] to
    /// reach the underlying `&dyn Event` for pattern-matching; the
    /// `Arc<dyn Event>` deref is transparent and existing downcast
    /// call sites (`as_any().downcast_ref::<Variant>()`) compile
    /// unchanged after the deref.
    pub fn subscribe(
        &self,
    ) -> tokio::sync::broadcast::Receiver<Arc<crate::event_envelope::ObservedEvent>> {
        self.shared.envelope_broadcast.subscribe()
    }

    /// Look up a live agent by id. Returns `None` after the agent's
    /// `AgentFinished` event has been emitted, or for ids the runtime
    /// never knew about. The returned [`AgentRef`] is a non-consuming
    /// handle safe to clone and hold alongside an `AgentHandle`.
    pub fn agent(&self, id: AgentId) -> Option<AgentRef> {
        self.shared.agents.lock().get(&id).cloned()
    }

    /// Cancel all in-flight work and await the dispatch task to finish. Idempotent.
    pub async fn shutdown(&self) {
        self.shared.cancel_root.cancel();
        let handle = self.dispatch.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    /// Take the observer task [`JoinHandle`]s out of the runtime.
    ///
    /// Each handle drives one [`Observer`] task that drains an
    /// [`ObserverQueue`](crate::event_bus::ObserverQueue). After
    /// this call the runtime no longer tracks them, so a second call
    /// returns an empty `Vec`. Used by [`Harness::shutdown_observers`]
    /// and by tests that need to await observer task completion
    /// directly.
    pub fn take_observer_tasks(&self) -> Vec<JoinHandle<()>> {
        self.shared
            .observers
            .lock()
            .iter_mut()
            .filter_map(|entry| entry.task.lock().take())
            .collect()
    }

    /// Shutdown every observer task with a deadline.
    ///
    /// Cancels the runtime's cancellation token, awaits the dispatch
    /// task to finish (within half the deadline), then joins every
    /// observer task within the remaining time. If the dispatch task
    /// did not finish in time the helper closes each observer queue
    /// itself so the consumer tasks can exit their recv loops.
    ///
    /// This is the canonical lifecycle helper for callers — including
    /// the planned `DriverSession::shutdown` — that own a [`Harness`]
    /// and need to wait for observer tasks to terminate before
    /// reporting shutdown complete.
    pub async fn shutdown_observers(&self, deadline: Duration) -> ShutdownObserverResult {
        self.shared.cancel_root.cancel();

        let dispatch_budget = deadline / 2;
        let dispatch_handle = self.dispatch.lock().unwrap().take();
        let dispatch_finished = match dispatch_handle {
            Some(h) => tokio::time::timeout(dispatch_budget, h).await.is_ok(),
            None => true,
        };
        if !dispatch_finished {
            // The bus did not exit in time. Close the queues
            // synchronously so the consumer tasks can finish.
            let entries = self.shared.observers.lock();
            for entry in entries.iter() {
                entry.queue.close();
            }
        }

        let observer_tasks = self.take_observer_tasks();
        let join_budget = deadline.saturating_sub(dispatch_budget);
        let mut joined = 0usize;
        let mut remaining = 0usize;
        for task in observer_tasks {
            match tokio::time::timeout(join_budget, task).await {
                Ok(_) => joined += 1,
                Err(_) => remaining += 1,
            }
        }
        ShutdownObserverResult { joined, remaining, dispatch_finished }
    }
}

pub struct HarnessBuilder {
    observers: Vec<Arc<dyn Observer>>,
    journal: Option<Arc<dyn Journal>>,
    extensions: Extensions,
    spawn_mw: Vec<Arc<dyn BoundaryMiddleware<Spawn>>>,
    model_mw: Vec<Arc<dyn InLoopMiddleware<ModelCall>>>,
    tool_mw: Vec<Arc<dyn InLoopMiddleware<ToolCall>>>,
    config: RuntimeConfig,
}

impl HarnessBuilder {
    pub fn new() -> Self {
        Self {
            observers: Vec::new(),
            journal: None,
            extensions: Extensions::new(),
            spawn_mw: Vec::new(),
            model_mw: Vec::new(),
            tool_mw: Vec::new(),
            config: RuntimeConfig::default(),
        }
    }

    pub fn observer(mut self, o: Arc<dyn Observer>) -> Self {
        self.observers.push(o);
        self
    }

    pub fn journal(mut self, j: Arc<dyn Journal>) -> Self {
        self.journal = Some(j);
        self
    }

    pub fn extension<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.extensions.insert(value);
        self
    }

    pub fn layer_spawn(mut self, m: Arc<dyn BoundaryMiddleware<Spawn>>) -> Self {
        self.spawn_mw.push(m);
        self
    }

    pub fn layer_model(mut self, m: Arc<dyn InLoopMiddleware<ModelCall>>) -> Self {
        self.model_mw.push(m);
        self
    }

    pub fn layer_tool(mut self, m: Arc<dyn InLoopMiddleware<ToolCall>>) -> Self {
        self.tool_mw.push(m);
        self
    }

    pub fn config(mut self, c: RuntimeConfig) -> Self {
        self.config = c;
        self
    }

    /// Construct the harness. Any error from the journal's
    /// [`crate::journal::Journal::max_seq`] read is surfaced via
    /// [`Result`]; the bus atomic is **never** silently reset to `0`
    /// after a journal read failure.
    ///
    /// Use this in production code that needs to handle rehydration
    /// errors explicitly. Tests and examples that do not need typed
    /// error handling can continue to call [`Self::build`], which
    /// delegates here and panics loudly on journal read failure.
    pub fn try_build(self) -> crate::Result<Harness> {
        let model_mw = self.model_mw;
        let spawn_mw = self.spawn_mw;
        let config = Arc::new(self.config);

        // Phase 2.5: seed the bus's sequence counter from the journal's
        // high-water mark so the first record appended after a process
        // restart is `max(prior seq) + 1`. A journal whose `max_seq`
        // returns `Ok(None)` (the default impl) falls back to `0`,
        // preserving the behavior of pre-Phase-2.5 harnesses. A journal
        // whose `max_seq` returns `Err` propagates the error and the
        // harness is not constructed.
        let start_seq: u64 = match &self.journal {
            Some(j) => j.max_seq()?.map(|n| n.saturating_add(1)).unwrap_or(0),
            None => 0,
        };

        let cancel_root = CancelToken::new();
        let live_agents = Arc::new(AtomicUsize::new(0));
        let (events_tx, events_rx) = mpsc::unbounded_channel::<Arc<dyn Event>>();

        let (envelope_broadcast, _) =
            tokio::sync::broadcast::channel::<Arc<crate::event_envelope::ObservedEvent>>(1024);

        let mut observers: Vec<ObserverEntry> = Vec::new();
        let mut bus_queues: Vec<Arc<ObserverQueue>> = Vec::with_capacity(self.observers.len());
        for o in self.observers {
            let queue = Arc::new(ObserverQueue::new(256));
            let o2 = o.clone();
            let q2 = queue.clone();
            let task = tokio::spawn(async move {
                while let Some(ev) = q2.recv().await {
                    o2.observe_arc(ev).await;
                }
            });
            observers.push(ObserverEntry {
                queue: queue.clone(),
                task: parking_lot::Mutex::new(Some(task)),
            });
            bus_queues.push(queue);
        }

        let bus = EventBus {
            observers: bus_queues,
            journal: self.journal.clone(),
            envelope_broadcast: envelope_broadcast.clone(),
            seq: Arc::new(AtomicUsize::new(start_seq as usize)),
            shutdown: cancel_root.as_inner().clone(),
        };

        let dispatch = tokio::spawn(bus.run(events_rx));

        let shared = Arc::new(RuntimeShared {
            spawn_mw: spawn_mw.into(),
            model_mw: model_mw.into(),
            tool_mw: self.tool_mw.into(),
            spawn_terminal: Arc::new(SpawnTerminal),
            model_terminal: Arc::new(ModelCallTerminal),
            tool_terminal: Arc::new(ToolCallTerminal),
            extensions: self.extensions,
            events: events_tx,
            envelope_broadcast,
            live_agents,
            agents: parking_lot::Mutex::new(HashMap::new()),
            config,
            cancel_root,
            journal: self.journal,
            observers: parking_lot::Mutex::new(observers),
        });

        Ok(Harness { shared, dispatch: std::sync::Mutex::new(Some(dispatch)) })
    }

    /// Construct the harness. Delegates to [`Self::try_build`] and
    /// panics with a descriptive message if the journal's
    /// [`crate::journal::Journal::max_seq`] read fails.
    ///
    /// Pre-Phase-2.5 callers that did not propagate a `Result` continue
    /// to use this entry point. Callers that need typed error handling
    /// should call [`Self::try_build`] directly.
    pub fn build(self) -> Harness {
        match self.try_build() {
            Ok(h) => h,
            Err(e) => panic!(
                "HarnessBuilder::build: journal rehydration failed: {e}. \
                 Use HarnessBuilder::try_build for typed error handling."
            ),
        }
    }
}

impl Default for HarnessBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct Agent {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) tools: Vec<Arc<dyn crate::tool::Tool>>,
    pub(crate) spawn_mw: Vec<Arc<dyn BoundaryMiddleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn InLoopMiddleware<ModelCall>>>,
    pub(crate) tool_mw: Vec<Arc<dyn InLoopMiddleware<ToolCall>>>,
    pub(crate) policy: Arc<dyn Policy>,
    pub(crate) params: ModelParams,
}

impl Agent {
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

    pub fn tool(mut self, tool: Arc<dyn crate::tool::Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn tools(&self) -> &[Arc<dyn crate::tool::Tool>] {
        &self.tools
    }

    pub fn layer_spawn(mut self, m: Arc<dyn BoundaryMiddleware<Spawn>>) -> Self {
        self.spawn_mw.push(m);
        self
    }

    pub fn layer_model(mut self, m: Arc<dyn InLoopMiddleware<ModelCall>>) -> Self {
        self.model_mw.push(m);
        self
    }

    pub fn layer_tool(mut self, m: Arc<dyn InLoopMiddleware<ToolCall>>) -> Self {
        self.tool_mw.push(m);
        self
    }

    pub fn params(mut self, params: ModelParams) -> Self {
        self.params = params;
        self
    }
}

pub struct AgentHandle {
    pub id: AgentId,
    cancel: CancelToken,
    address: Address,
    inbox: crate::mailbox::Inbox,
    snapshot_rx: watch::Receiver<HistorySnapshot>,
    join: parking_lot::Mutex<Option<JoinHandle<Result<Arc<Message>>>>>,
}

impl AgentHandle {
    pub fn address(&self) -> Address {
        self.address.clone()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Reason the token was cancelled for, if any. Exposed for
    /// diagnostics; production cancellation paths emit
    /// `Error::Cancelled(reason)` from the session itself.
    pub fn cancel_reason(&self) -> CancelReason {
        self.cancel.reason()
    }

    pub fn snapshot(&self) -> Arc<HistorySnapshot> {
        Arc::new(self.snapshot_rx.borrow().clone())
    }

    pub async fn join(self) -> Result<Arc<Message>> {
        let join = self.join.lock().take();
        match join {
            Some(j) => j.await.map_err(|e| Error::Join(e.to_string()))?,
            None => Err(Error::Join("handle already joined".into())),
        }
    }
}

pub(crate) fn child_cx(
    agent_id: AgentId,
    depth: usize,
    cancel: CancelToken,
    shared: Arc<RuntimeShared>,
    extras: Extensions,
    inbox: crate::mailbox::Inbox,
) -> Cx {
    Cx::child(agent_id, depth, cancel, shared, extras, inbox)
}

struct SpawnTerminal;

#[async_trait]
impl BoundaryTerminal<Spawn> for SpawnTerminal {
    async fn run(&self, req: SpawnReq) -> Result<AgentHandle> {
        // `spawn_mw` is intentionally not threaded into the terminal — it
        // already ran in the chain built by the `Spawner::dispatch` impl.
        // The terminal reads everything it needs from `SpawnReq`.
        let Agent { provider, tools, spawn_mw: _, model_mw, tool_mw, policy, params } = req.agent;

        let shared = req.runtime;
        // `req.parent_cancel` is the raw `CancellationToken` for
        // middleware-surface stability; the typed root lives on the
        // runtime. The terminal derives the child token from the
        // typed root so the new agent's `CancelToken` inherits the
        // shared `root_reason` Arc automatically.
        let tools = Arc::new(ToolSet::new(tools));

        let child_id = AgentId::alloc();
        let cancel = shared.cancel_root.child_token();
        shared.live_agents.fetch_add(1, Ordering::SeqCst);

        let (inbox, addr) = match req.inbox {
            Some(m) => {
                // Caller supplied a Mailbox. The Inbox goes to the
                // session; the Address is held by external senders.
                // The handle's `inbox_tx` field (now an Address) is
                // a fresh clone of the bundled Address so that
                // `handle.address()` and the caller's pre-built
                // Address refer to the same target.
                m.into_parts()
            }
            None => {
                // No caller-supplied Mailbox — build a fresh inbox
                // and matching address.
                let m = crate::mailbox::Mailbox::create();
                m.into_parts()
            }
        };
        let (snap_tx, snap_rx) = watch::channel(HistorySnapshot { messages: Vec::new(), turn: 0 });

        let mut extras = Extensions::new();
        extras.insert(provider.clone());
        extras.insert(Arc::new(policy.clone()));
        extras.insert(tools.clone());
        extras.insert(Arc::new(model_mw.clone()));
        extras.insert(Arc::new(tool_mw.clone()));
        extras.insert(Arc::new(params.clone()));

        let child_cx =
            child_cx(child_id, req.depth, cancel.clone(), shared.clone(), extras, inbox.clone());

        let policy_label = std::any::type_name_of_val(&*policy).to_string();
        let _ = shared.events.send(Arc::new(AgentSpawned {
            agent: child_id,
            parent: req.parent,
            policy: policy_label,
        }) as Arc<dyn Event>);

        // Register the live-agent handle before the join task can
        // emit AgentFinished, so observers that race on AgentSpawned
        // and call `Harness::agent(id)` always see Some during the
        // agent's lifetime.
        shared
            .agents
            .lock()
            .insert(child_id, AgentRef::new(cancel.clone(), addr.clone(), snap_rx.clone()));

        let history: Vec<Arc<Message>> = req.seed.to_vec();
        for m in &history {
            let _ = shared
                .events
                .send(Arc::new(MessageAppended { agent: child_id, message: m.clone() })
                    as Arc<dyn Event>);
        }
        let _ = snap_tx.send(HistorySnapshot { messages: history.clone(), turn: 0 });

        let session = Session::new(
            child_cx,
            provider,
            tools,
            model_mw.into(),
            tool_mw.into(),
            history,
            inbox.clone(),
            snap_tx,
            shared.config.clone(),
        );

        let live = shared.live_agents.clone();
        let events = shared.events.clone();

        let join = tokio::spawn(async move {
            let result = policy.run(session).await;
            live.fetch_sub(1, Ordering::SeqCst);
            let err_str = result.as_ref().err().map(|e| e.to_string());
            let _ =
                events
                    .send(Arc::new(AgentFinished { agent: child_id, error: err_str })
                        as Arc<dyn Event>);
            shared.agents.lock().remove(&child_id);
            result
        });

        Ok(AgentHandle {
            id: child_id,
            cancel,
            address: addr,
            inbox,
            snapshot_rx: snap_rx,
            join: parking_lot::Mutex::new(Some(join)),
        })
    }
}

impl Drop for AgentHandle {
    fn drop(&mut self) {
        // Close the inbox so pending recv() calls return None and
        // the agent's policy can exit. Without this, dropping the
        // handle leaves the inbox open forever (held by the
        // spawned task), and Service-style policies that block on
        // recv() would hang.
        self.inbox.close();
    }
}

struct ModelCallTerminal;

#[async_trait]
impl Terminal<ModelCall> for ModelCallTerminal {
    async fn run(&self, request: Request, cx: Cx) -> Result<Outcome> {
        let provider = cx
            .get::<Arc<dyn Provider>>()
            .ok_or_else(|| Error::Provider("no provider in Cx extensions".into()))?
            .clone();
        let cancel = cx.inner.cancel.clone();
        let events = cx.inner.events.clone();
        let agent_id = cx.agent_id();

        // Clone the event-bus sender so both the `on_text` and
        // `on_reasoning` closures can fire independently. The clone
        // keeps the bus alive for the duration of the stream.
        let events_for_text = events.clone();
        let on_text = move |t: String| {
            let _ = events_for_text
                .send(Arc::new(TextDelta { agent: agent_id, text: t }) as Arc<dyn Event>);
        };
        // Mirror of `on_text`: each `Delta::Reasoning(s)` the provider
        // emits fires a `ReasoningDelta` event on the bus so UI
        // subscribers see reasoning as it streams, in addition to the
        // final `Block::Reasoning` that lands on `MessageAppended`.
        let on_reasoning = move |t: String| {
            let _ = events
                .send(Arc::new(ReasoningDelta { agent: agent_id, text: t }) as Arc<dyn Event>);
        };

        let (content, stop, usage) =
            run_provider_stream(provider, request, cancel, on_text, on_reasoning).await?;
        let tool_uses = extract_tool_uses(&content);
        let message = Arc::new(Message { role: crate::content::Role::ASSISTANT, content });
        Ok(Outcome { message, stop, tool_uses, usage })
    }
}

struct ToolCallTerminal;

#[async_trait]
impl Terminal<ToolCall> for ToolCallTerminal {
    async fn run(&self, invoke: ToolInvoke, cx: Cx) -> Result<crate::content::Content> {
        invoke.tool.call(invoke.input, cx).await
    }
}

pub use crate::event_bus::Observer;
