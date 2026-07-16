use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agent_ref::AgentRef;
use crate::config::RuntimeConfig;
use crate::content::Message;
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
    pub(crate) broadcast: tokio::sync::broadcast::Sender<Arc<dyn Event>>,
    pub(crate) live_agents: Arc<AtomicUsize>,
    pub(crate) agents: parking_lot::Mutex<HashMap<AgentId, AgentRef>>,
    pub(crate) config: Arc<RuntimeConfig>,
    pub(crate) cancel_root: CancellationToken,
    pub(crate) journal: Option<Arc<dyn Journal>>,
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

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<dyn Event>> {
        self.shared.broadcast.subscribe()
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
                    o2.observe_arc(ev).await;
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
            agents: parking_lot::Mutex::new(HashMap::new()),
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
    cancel: CancellationToken,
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
    cancel: CancellationToken,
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
        let parent_cancel = req.parent_cancel;
        let tools = Arc::new(ToolSet::new(tools));

        let child_id = AgentId::alloc();
        let cancel = parent_cancel.child_token();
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

pub use crate::event_bus::Observer;
