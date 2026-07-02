use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::RuntimeConfig;
use crate::content::Message;
use crate::context::Cx;
use crate::context::Extensions;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::AgentSpawned;
use crate::event::Custom;
use crate::event::Event;
use crate::event::MessageAppended;
use crate::event::TextDelta;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::mailbox::Address;
use crate::mailbox::Signal;
use crate::mailbox::mailbox;
use crate::middleware::Middleware;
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
    pub(crate) spawn_mw: Arc<[Arc<dyn Middleware<Spawn>>]>,
    pub(crate) model_mw: Arc<[Arc<dyn Middleware<ModelCall>>]>,
    pub(crate) tool_mw: Arc<[Arc<dyn Middleware<ToolCall>>]>,
    pub(crate) spawn_terminal: Arc<dyn Terminal<Spawn>>,
    pub(crate) model_terminal: Arc<dyn Terminal<ModelCall>>,
    pub(crate) tool_terminal: Arc<dyn Terminal<ToolCall>>,
    pub(crate) extensions: Extensions,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    pub(crate) broadcast: tokio::sync::broadcast::Sender<Arc<dyn Event>>,
    pub(crate) live_agents: Arc<AtomicUsize>,
    pub(crate) config: Arc<RuntimeConfig>,
    pub(crate) cancel_root: CancellationToken,
    pub(crate) journal: Option<Arc<dyn Journal>>,
}

#[async_trait]
pub trait Observer: Send + Sync {
    async fn observe(&self, event: &dyn Event);
}

pub struct EventBus {
    observers: Vec<ObserverEntry>,
    journal: Option<Arc<dyn Journal>>,
    broadcast: tokio::sync::broadcast::Sender<Arc<dyn Event>>,
    seq: Arc<AtomicUsize>,
    shutdown: CancellationToken,
}

struct ObserverEntry {
    queue: Arc<ObserverQueue>,
}

/// Bounded FIFO per-observer queue. Spec §9: drop-oldest with a `Lagged`
/// signal in the queue itself. The bus calls `push`; the observer task calls
/// `recv().await`. The `permits` semaphore counts the number of items waiting
/// in the queue and provides race-free wakeup.
pub(crate) struct ObserverQueue {
    inner: parking_lot::Mutex<VecDeque<Arc<dyn Event>>>,
    permits: tokio::sync::Semaphore,
    cap: usize,
}

impl ObserverQueue {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            inner: parking_lot::Mutex::new(VecDeque::with_capacity(cap)),
            permits: tokio::sync::Semaphore::new(0),
            cap,
        }
    }

    /// Push an event. If the queue is at capacity, drop the oldest event and
    /// append a `Custom { kind: "observer_lagged" }` marker immediately after
    /// the new event so the observer can detect the gap on its next recv.
    /// The cap is strictly honored for actual events; the marker may push
    /// the queue to `cap + 1` transiently. Returns the number of events
    /// dropped.
    pub(crate) fn push(&self, ev: Arc<dyn Event>) -> usize {
        let mut q = self.inner.lock();
        let dropped = if q.len() >= self.cap {
            q.pop_front();
            1
        } else {
            0
        };
        let agent = ev.agent();
        q.push_back(ev);
        if dropped > 0 {
            let marker = Arc::new(Custom {
                agent,
                kind: "observer_lagged".into(),
                data: serde_json::json!({ "dropped": dropped }),
            }) as Arc<dyn Event>;
            q.push_back(marker);
        }
        self.permits.add_permits(1);
        dropped
    }

    pub(crate) async fn recv(&self) -> Option<Arc<dyn Event>> {
        let permit = self.permits.acquire().await.ok()?;
        permit.forget();
        self.inner.lock().pop_front()
    }
}

impl EventBus {
    async fn run(self, mut rx: mpsc::UnboundedReceiver<Arc<dyn Event>>) {
        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => break,
                ev = rx.recv() => {
                    let Some(ev) = ev else { break };
                    let agent = ev.agent();
                    let seq = self.seq.fetch_add(1, Ordering::SeqCst) as u64;
                    let record = crate::journal::Record { seq, ts_millis: now_millis(), agent, event: ev.clone() };
                    if let Some(j) = &self.journal {
                        if let Err(e) = j.append(&record).await {
                            tracing::error!(error = %e, "journal append failed");
                        }
                    }
                    let _ = self.broadcast.send(ev.clone());
                    // The agent never blocks on an observer: per-observer
                    // queues drop oldest on overflow and insert a
                    // `Custom { kind: "observer_lagged" }` marker.
                    for entry in &self.observers {
                        entry.queue.push(ev.clone());
                    }
                }
            }
        }
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub struct Harness {
    shared: Arc<RuntimeShared>,
    dispatch: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Harness {
    pub fn builder() -> HarnessBuilder {
        HarnessBuilder::new()
    }

    pub async fn spawn(&self, agent: Agent, input: impl Into<String>) -> Result<AgentHandle> {
        let cx = root_cx(self.shared.clone());
        cx.spawn(agent, input).await
    }

    /// Replay the journal for `id` and spawn a new agent whose history is the
    /// projected `MessageAppended` events. Requires a `Journal` to be installed
    /// via `HarnessBuilder::journal(...)`. Spec §7 / §12.8.
    pub async fn resume(&self, agent: Agent, id: AgentId) -> Result<AgentHandle> {
        let journal = self.shared.journal.as_ref().ok_or_else(|| {
            Error::Journal(
                "resume requires a journal installed via HarnessBuilder::journal(...)".into(),
            )
        })?;
        let mut history: Vec<Arc<Message>> = Vec::new();
        let mut stream = journal.load(id);
        use futures::StreamExt;
        while let Some(rec) = stream.next().await {
            let rec = rec?;
            if let Some(ma) = rec.event.as_any().downcast_ref::<MessageAppended>() {
                history.push(ma.message.clone());
            }
        }
        let cx = root_cx(self.shared.clone());
        cx.spawn_with_history(agent, history).await
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<dyn Event>> {
        self.shared.broadcast.subscribe()
    }

    /// Build a root `Cx` backed by this harness's runtime. Useful for
    /// driving `Tool::call` from outside an agent — for example, a tool
    /// that needs to spawn sub-agents via `cx.spawn(...)`.
    pub fn root_cx(&self) -> Cx {
        root_cx(self.shared.clone())
    }

    /// Cancel all in-flight work and await the dispatch task to finish. Idempotent.
    pub async fn shutdown(&self) {
        self.shared.cancel_root.cancel();
        let handle = self.dispatch.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

pub struct HarnessBuilder {
    observers: Vec<Arc<dyn Observer>>,
    journal: Option<Arc<dyn Journal>>,
    extensions: Extensions,
    spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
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

    pub fn layer_spawn(mut self, m: Arc<dyn Middleware<Spawn>>) -> Self {
        self.spawn_mw.push(m);
        self
    }

    pub fn layer_model(mut self, m: Arc<dyn Middleware<ModelCall>>) -> Self {
        self.model_mw.push(m);
        self
    }

    pub fn layer_tool(mut self, m: Arc<dyn Middleware<ToolCall>>) -> Self {
        self.tool_mw.push(m);
        self
    }

    pub fn config(mut self, c: RuntimeConfig) -> Self {
        self.config = c;
        self
    }

    pub fn build(self) -> Harness {
        let model_mw = self.model_mw;
        let spawn_mw = self.spawn_mw;
        let config = Arc::new(self.config);

        let cancel_root = CancellationToken::new();
        let live_agents = Arc::new(AtomicUsize::new(0));
        let (events_tx, events_rx) = mpsc::unbounded_channel::<Arc<dyn Event>>();

        let (broadcast, _) = tokio::sync::broadcast::channel(1024);

        let mut observers: Vec<ObserverEntry> = Vec::new();
        for o in self.observers {
            let queue = Arc::new(ObserverQueue::new(256));
            let o2 = o.clone();
            let q2 = queue.clone();
            tokio::spawn(async move {
                while let Some(ev) = q2.recv().await {
                    o2.observe(&*ev).await;
                }
            });
            observers.push(ObserverEntry { queue });
        }

        let bus = EventBus {
            observers,
            journal: self.journal.clone(),
            broadcast: broadcast.clone(),
            seq: Arc::new(AtomicUsize::new(0)),
            shutdown: cancel_root.clone(),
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
            broadcast,
            live_agents,
            config,
            cancel_root,
            journal: self.journal,
        });

        Harness { shared, dispatch: std::sync::Mutex::new(Some(dispatch)) }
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
    pub(crate) spawn_mw: Vec<Arc<dyn Middleware<Spawn>>>,
    pub(crate) model_mw: Vec<Arc<dyn Middleware<ModelCall>>>,
    pub(crate) tool_mw: Vec<Arc<dyn Middleware<ToolCall>>>,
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

    pub fn layer_spawn(mut self, m: Arc<dyn Middleware<Spawn>>) -> Self {
        self.spawn_mw.push(m);
        self
    }

    pub fn layer_model(mut self, m: Arc<dyn Middleware<ModelCall>>) -> Self {
        self.model_mw.push(m);
        self
    }

    pub fn layer_tool(mut self, m: Arc<dyn Middleware<ToolCall>>) -> Self {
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
    cancel: CancellationToken,
    inbox_tx: mpsc::Sender<Signal>,
    snapshot_rx: watch::Receiver<HistorySnapshot>,
    join: parking_lot::Mutex<Option<JoinHandle<Result<Arc<Message>>>>>,
}

impl AgentHandle {
    pub fn address(&self) -> Address {
        Address { id: self.id, tx: self.inbox_tx.clone() }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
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

pub(crate) fn root_cx(shared: Arc<RuntimeShared>) -> Cx {
    Cx::child(AgentId::alloc(), 0, shared.cancel_root.clone(), shared, Extensions::new())
}

pub(crate) fn child_cx(
    agent_id: AgentId,
    depth: usize,
    cancel: CancellationToken,
    shared: Arc<RuntimeShared>,
    extras: Extensions,
) -> Cx {
    Cx::child(agent_id, depth, cancel, shared, extras)
}

struct SpawnTerminal;

#[async_trait]
impl Terminal<Spawn> for SpawnTerminal {
    async fn run(&self, req: SpawnReq, cx: Cx) -> Result<AgentHandle> {
        // `spawn_mw` is intentionally not threaded into the terminal — it
        // already ran in the chain built by `Cx::spawn_with_history`. We pull
        // only `model_mw` and `tool_mw` into extensions for the session to use.
        let Agent { provider, tools, spawn_mw: _, model_mw, tool_mw, policy, params } = req.agent;

        let shared: Arc<RuntimeShared> = cx
            .get::<Arc<RuntimeShared>>()
            .ok_or_else(|| Error::Provider("no runtime shared in Cx".into()))?
            .clone();

        let parent_cancel = cx.cancel_token();
        let tools = Arc::new(ToolSet::new(tools));

        let child_id = AgentId::alloc();
        let cancel = parent_cancel.child_token();
        shared.live_agents.fetch_add(1, Ordering::SeqCst);

        let (tx, rx) = mailbox(shared.config.inbox_capacity);
        let (snap_tx, snap_rx) = watch::channel(HistorySnapshot { messages: Vec::new(), turn: 0 });

        let mut extras = Extensions::new();
        extras.insert(provider.clone());
        extras.insert(Arc::new(policy.clone()));
        extras.insert(tools.clone());
        extras.insert(Arc::new(model_mw.clone()));
        extras.insert(Arc::new(tool_mw.clone()));
        extras.insert(Arc::new(params.clone()));

        let child_cx = child_cx(child_id, req.depth, cancel.clone(), shared.clone(), extras);

        let policy_label = std::any::type_name_of_val(&*policy).to_string();
        let _ = shared.events.send(Arc::new(AgentSpawned {
            agent: child_id,
            parent: Some(req.parent),
            policy: policy_label,
        }) as Arc<dyn Event>);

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
            rx,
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
            result
        });

        Ok(AgentHandle {
            id: child_id,
            cancel,
            inbox_tx: tx,
            snapshot_rx: snap_rx,
            join: parking_lot::Mutex::new(Some(join)),
        })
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
        let cancel = cx.cancel_token();
        let events = cx.inner.events.clone();
        let agent_id = cx.agent_id();

        let on_text = move |t: String| {
            let _ = events.send(Arc::new(TextDelta { agent: agent_id, text: t }) as Arc<dyn Event>);
        };

        let (content, stop, usage) =
            run_provider_stream(provider, request, cancel, on_text).await?;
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

#[cfg(test)]
mod observer_queue_tests {
    use super::*;
    use crate::event::AgentFinished;
    use crate::event::Custom;
    use crate::event::Event;

    fn ev() -> Arc<dyn Event> {
        Arc::new(AgentFinished { agent: crate::id::AgentId::alloc(), error: None })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn push_within_cap_preserves_order_no_markers() {
        let q = ObserverQueue::new(4);
        for _ in 0..3 {
            q.push(ev());
        }
        for _ in 0..3 {
            assert!(q.recv().await.unwrap().agent().as_u64() > 0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overflow_drops_oldest_and_appends_lag_marker() {
        let q = ObserverQueue::new(2);
        q.push(ev());
        q.push(ev());
        // Third push overflows: drops oldest, pushes new event, then marker.
        // Queue: [ev2, ev3, marker].
        let dropped = q.push(ev());
        assert_eq!(dropped, 1, "one event dropped on overflow");
        assert!(q.recv().await.is_some(), "ev2 still queued");
        assert!(q.recv().await.is_some(), "ev3 is the new tail");
        let marker: Arc<dyn Event> = q.recv().await.unwrap();
        let lag = marker
            .as_any()
            .downcast_ref::<Custom>()
            .expect("last item after overflow must be a Lagged marker");
        assert_eq!(lag.kind, "observer_lagged");
        assert_eq!(lag.data["dropped"], 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn multiple_overflows_each_emit_a_marker() {
        let q = ObserverQueue::new(2);
        q.push(ev()); // [ev1]
        q.push(ev()); // [ev1, ev2]
        q.push(ev()); // pop ev1, [ev2, ev3, marker1]
        q.push(ev()); // pop ev2, [ev3, marker1, ev4, marker2]
        // Drain and count Custom events; expect two markers (one per overflow).
        let mut real = 0;
        let mut markers = 0;
        for _ in 0..4 {
            let ev = q.recv().await.unwrap();
            if ev.as_any().downcast_ref::<Custom>().is_some() {
                markers += 1;
            } else {
                real += 1;
            }
        }
        assert_eq!(markers, 2, "two overflows => two Lagged markers");
        assert_eq!(real, 2, "two real events survive (ev3, ev4)");
    }
}
