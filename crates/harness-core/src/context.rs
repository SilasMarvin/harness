use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cancel::CancelCause;
use crate::cancel::CancelScope;
use crate::content::Content;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::event::AgentFinished;
use crate::event::AgentSpawned;
use crate::event::Event;
use crate::event::MessageAppended;
use crate::event::Unknown;
use crate::id::AgentId;
use crate::lineage::Lineage;
use crate::mailbox::Address;
use crate::mailbox::Delivery;
use crate::mailbox::Endpoint;
use crate::mailbox::InboxShared;
use crate::mailbox::Mailbox;
use crate::mailbox::Signal;
use crate::middleware::Next;
use crate::middleware::ToolCall;
use crate::middleware::ToolInvoke;
use crate::middleware::compose;
use crate::runtime::Agent;
use crate::runtime::RuntimeShared;
use crate::runtime::Writer;
use crate::runtime::run_tool_chain;
use crate::scope::CallScope;
use crate::scope::SpawnScope;
use crate::tool::ToolSet;
use crate::tool::ToolValue;

/// An agent's view of the runtime, shared by its policy, middleware, and tools: its identity,
/// cancellation, messaging, events, extensions, and sub-agent spawning. Cheap to clone.
#[derive(Clone)]
pub struct Cx {
    pub(crate) inner: Arc<CxInner>,
    /// The model call this `Cx` was handed to middleware for.
    call: Option<Arc<CallState>>,
    /// The tool use this `Cx` was handed to a tool call for.
    tool_use: Option<Arc<str>>,
    /// The scope of the call this `Cx` was handed to, if it has one; otherwise sub-agents join
    /// the agent's own.
    spawn_scope: Option<SpawnScope>,
    /// The [`depth`](ToolInvoke::depth) of the tool call this `Cx` was handed to; 0 outside one.
    tool_depth: u32,
}

/// One model call: its id within the agent, and the attempts the model terminal has made at it.
pub(crate) struct CallState {
    id: u64,
    attempts: AtomicU32,
}

pub(crate) struct CxInner {
    pub(crate) agent_id: AgentId,
    name: Option<String>,
    pub(crate) lineage: Lineage,
    pub(crate) scope: CancelScope,
    /// The sub-agents it spawns, cancelled and waited for when it finishes.
    pub(crate) children: SpawnScope,
    /// Fixed the first time it is read after the agent is cancelled.
    pub(crate) cause: OnceLock<CancelCause>,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    pub(crate) extensions: Extensions,
    pub(crate) rt: Arc<RuntimeShared>,
    pub(crate) turn: AtomicU32,
    /// The id of the agent's latest model call.
    calls: AtomicU64,
    pub(crate) inbox: Arc<InboxShared>,
    pub(crate) writer: Writer,
    /// The agent's tool chain, which its tool calls and [`invoke_tool`](Cx::invoke_tool) run.
    pub(crate) tool_chain: Next<ToolCall>,
    /// The registration of a [`for_test`](Cx::for_test) `Cx`, released with its last clone.
    _endpoint: Option<Endpoint>,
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
        tool_chain: Next<ToolCall>,
    ) -> Self {
        Self {
            inner: Arc::new(CxInner {
                agent_id,
                name: None,
                lineage,
                children: SpawnScope::new(scope.child()),
                scope,
                cause: OnceLock::new(),
                events: runtime.events.clone(),
                extensions: runtime.extensions.clone(),
                turn: AtomicU32::new(turn),
                calls: AtomicU64::new(0),
                rt: runtime,
                inbox,
                writer: Writer::new(),
                tool_chain,
                _endpoint: None,
            }),
            call: None,
            tool_use: None,
            spawn_scope: None,
            tool_depth: 0,
        }
    }

    /// This `Cx` for an agent named `name`. Only a `Cx` nothing else holds yet can be named.
    pub(crate) fn named(mut self, name: Option<String>) -> Self {
        Arc::get_mut(&mut self.inner).expect("a new Cx is unshared").name = name;
        self
    }

    /// A `Cx` for a new model call, with the call's id.
    pub(crate) fn for_call(&self) -> (Cx, u64) {
        let id = self.inner.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let call = Arc::new(CallState { id, attempts: AtomicU32::new(0) });
        let cx = Cx { call: Some(call), tool_use: None, spawn_scope: None, ..self.clone() };
        (Cx { tool_depth: 0, ..cx }, id)
    }

    /// A `Cx` for the tool call answering tool use `id`.
    pub(crate) fn for_tool_use(&self, id: &str) -> Cx {
        let cx = Cx { call: None, tool_use: Some(id.into()), spawn_scope: None, ..self.clone() };
        Cx { tool_depth: 0, ..cx }
    }

    /// This `Cx` with a scope of its own for the sub-agents spawned through it, inside the
    /// current one. The returned guard closes it.
    pub(crate) fn scoped(mut self) -> (Cx, CallScope) {
        let scope = self.spawn_scope().child();
        self.spawn_scope = Some(scope.clone());
        (self, CallScope::new(scope))
    }

    /// The scope sub-agents spawned through this `Cx` join unless detached.
    pub(crate) fn spawn_scope(&self) -> &SpawnScope {
        self.spawn_scope.as_ref().unwrap_or(&self.inner.children)
    }

    /// The id of the model call this `Cx` belongs to, as reported by its events, and its next
    /// attempt number, counting this one. `(0, 1)` outside a model call.
    pub(crate) fn next_attempt(&self) -> (u64, u32) {
        match &self.call {
            Some(call) => (call.id, call.attempts.fetch_add(1, Ordering::SeqCst) + 1),
            None => (0, 1),
        }
    }

    /// The id of the model call this `Cx` was handed to middleware for: it numbers the agent's
    /// model calls from 1, and events of the call carry it. `None` outside model-call middleware.
    pub fn model_call_id(&self) -> Option<u64> {
        self.call.as_ref().map(|c| c.id)
    }

    /// The id of the tool use this `Cx` was handed to a tool for; `None` outside a tool call. A
    /// sub-agent spawned with this `Cx` records it in
    /// [`AgentSpawned::tool_use`](crate::AgentSpawned::tool_use).
    pub fn tool_use_id(&self) -> Option<&str> {
        self.tool_use.as_deref()
    }

    /// How many tool calls the call this `Cx` was handed to is nested in: 0 for one no tool made,
    /// such as the model's or a policy's, and one more than its caller's for one a tool made with
    /// [`invoke_tool`](Self::invoke_tool). 0 outside a tool call.
    pub fn tool_depth(&self) -> u32 {
        self.tool_depth
    }

    /// This agent's id.
    pub fn agent_id(&self) -> AgentId {
        self.inner.agent_id
    }

    /// This agent's [`name`](crate::Agent::name), if it has one.
    pub fn agent_name(&self) -> Option<&str> {
        self.inner.name.as_deref()
    }

    /// This agent's ancestors, nearest first.
    pub fn lineage(&self) -> &Lineage {
        &self.inner.lineage
    }

    /// The lineage of a child of this agent, which sub-agents spawned with [`Cx::spawn`] get.
    pub(crate) fn child_lineage(&self) -> Lineage {
        self.inner.lineage.child(self.inner.agent_id)
    }

    /// 1 for a root agent, parent depth + 1 for any other. Derived from [`lineage`](Self::lineage).
    pub fn depth(&self) -> usize {
        self.inner.lineage.depth()
    }

    /// Turns this agent has completed: the assistant messages it has appended over its life,
    /// including those before a resume and those a context checkpoint has since removed from its
    /// history. A model call in progress attempts turn `turn() + 1`; one that fails counts
    /// nothing.
    pub fn turn(&self) -> u32 {
        self.inner.turn.load(Ordering::SeqCst)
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
    /// [`CancelCause::Cancelled`] if this agent or an ancestor was cancelled on purpose, and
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
    pub fn mailbox(&self) -> Mailbox {
        self.inner.rt.mailbox()
    }

    /// The address of agent `id`.
    pub fn address_of(&self, id: AgentId) -> Address {
        self.inner.rt.address_of(id)
    }

    /// Send `content` to `to`, attributed to this agent.
    pub async fn send(&self, to: &Address, content: Content) -> Result<()> {
        let delivery = Delivery::new(Some(self.agent_id()), content, None, None);
        to.send(Signal::Deliver(delivery)).await
    }

    /// Send `content` to `to` and wait up to `timeout` for the recipient to answer with
    /// [`Cx::reply`]. Pass [`Duration::MAX`] to wait as long as the recipient runs. The reply is
    /// handed straight to this call and never enters this agent's inbox. Closing this agent's
    /// inbox does not affect a request in flight.
    ///
    /// Fails with [`Error::NoReply`] if the recipient stops without replying,
    /// [`Error::ErrorReply`] if it answers with [`reply_error`](Self::reply_error),
    /// [`Error::TimedOut`] once `timeout` expires, [`Error::Cancelled`] if this agent is
    /// cancelled, and [`Error::Closed`] if this agent finishes first. A reply that arrives after
    /// the request failed is refused, and its sender's `reply` fails with
    /// [`Error::RequestWithdrawn`].
    pub async fn request(
        &self,
        to: &Address,
        content: Content,
        timeout: Duration,
    ) -> Result<Delivery> {
        let cancel = &self.inner.scope.token;
        crate::mailbox::request(
            self.agent_id(),
            &self.inner.inbox,
            to,
            content,
            timeout,
            Some(cancel),
        )
        .await
    }

    /// Answer `to` with `content`. Fails with [`Error::NoReplyTo`] if its sender did not ask for a
    /// reply and [`Error::RequestWithdrawn`] if the sender has stopped waiting.
    pub async fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        crate::mailbox::reply(&self.inner.rt.router, self.agent_id(), to, content, false)
    }

    /// Answer `to` with an error: the requester's `request` fails with [`Error::ErrorReply`]
    /// holding `message`. Fails as [`reply`](Self::reply) does.
    pub async fn reply_error(&self, to: &Delivery, message: impl Into<String>) -> Result<()> {
        let content = crate::content::text_content(message);
        crate::mailbox::reply(&self.inner.rt.router, self.agent_id(), to, content, true)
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
    /// future is dropped, as when a cancel stops the calling tool.
    ///
    /// Fails with [`Error::InvalidEvent`] for a telemetry event, an event that does not belong to
    /// this agent, and the runtime's own durable events ([`AgentSpawned`], [`MessageAppended`],
    /// [`AgentFinished`], [`ContextCheckpoint`](crate::ContextCheckpoint),
    /// [`Unknown`](crate::Unknown)). Fails with [`Error::Closed`] once the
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

    /// Call the tool `name` from `tools` with `input` through this agent's tool chain, as a tool
    /// answering the model is called, and return its result, so a tool can call other tools.
    /// Tool middleware sees the call, with a fresh [`id`](ToolInvoke::id) and a
    /// [`depth`](ToolInvoke::depth) one more than this `Cx`'s if a tool makes it, and 0 otherwise;
    /// its `Cx` keeps this one's [`tool_use_id`](Self::tool_use_id). The call is not part of the
    /// history: nothing is appended or journaled for it, and no tool-call events are sent. A
    /// caller outside a tool, such as a policy, converts a failure to its own error: a
    /// stop into [`Error`] with `From<Stop>`, and a failure as it sees fit.
    ///
    /// As for any tool call, a panic fails the call and sub-agents the tool spawns end with the
    /// call. Fails with [`Stop::Cancelled`](crate::Stop::Cancelled) as soon as the agent is
    /// cancelled or the call this `Cx` belongs to ends, and that call waits for the returned future
    /// to finish or be dropped, even when it runs on a task of its own.
    pub async fn invoke_tool(
        &self,
        tools: Arc<ToolSet>,
        name: &str,
        input: serde_json::Value,
    ) -> Result<ToolValue, ToolError> {
        let cancel = self.spawn_scope().cancel_scope().token();
        if cancel.is_cancelled() {
            return Err(Error::Cancelled.into());
        }
        let _caller_open = self.spawn_scope().hold();
        let tool_depth = if self.tool_use.is_some() { self.tool_depth + 1 } else { 0 };
        let cx = Cx { call: None, tool_depth, ..self.clone() };
        let (cx, scope) = cx.scoped();
        let invoke = ToolInvoke {
            id: format!("invoke-{}", uuid::Uuid::new_v4()),
            name: name.to_string(),
            input,
            tools,
            cx,
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled.into()),
            result = run_tool_chain(self.inner.tool_chain.clone(), invoke) => result,
        };
        scope.close().await;
        result
    }

    /// Begin spawning a sub-agent of this agent: its lineage is this agent's
    /// [`lineage`](Self::lineage) with this agent prepended, and its cancel token is a child of
    /// this agent's.
    ///
    /// The sub-agent belongs to the call this `Cx` was handed to: a tool call, model call or
    /// context update. When that call ends, the sub-agent is cancelled, and the call's result
    /// waits until it has finished. Spawned through the agent's own `Cx`, as a policy does, or
    /// with [`outlive_call`](crate::SpawnBuilder::outlive_call), it belongs to the agent, which
    /// cancels it and waits for it when it finishes. A
    /// [`detached`](crate::SpawnBuilder::detached) one belongs to neither. Spawning into a call or
    /// agent that has ended fails with [`Error::Cancelled`], or [`Error::ShutDown`] if the
    /// runtime's shutdown ended it.
    ///
    /// Configure the returned builder with
    /// [`prompt`](crate::SpawnBuilder::prompt) or [`history`](crate::SpawnBuilder::history), then
    /// [`execute`](crate::SpawnBuilder::execute) it.
    pub fn spawn(&self, agent: Agent) -> crate::spawn::SpawnBuilder<'_, Self> {
        crate::spawn::SpawnBuilder::new(self, agent)
    }

    /// Build a `Cx` for testing a `Tool` outside an agent. The returned `Cx` belongs to a "test
    /// agent" that never runs: an [`Endpoint`] with a cancel token of its own that shutdown also
    /// cancels, and the runtime's extensions, but no session or policy. Requests made through it
    /// receive their replies. Its id is unregistered when the last clone drops.
    ///
    /// The test agent is a root agent. Sub-agents spawned from this `Cx` have it as their parent.
    /// It does not appear in the event log unless a tool emits or records events on its behalf.
    /// To exchange messages with agents from outside any agent, use
    /// [`Harness::endpoint`](crate::Harness::endpoint).
    pub fn for_test(harness: &crate::runtime::Harness) -> Self {
        let shared = harness.shared.clone();
        let endpoint = Endpoint::new(shared.router.clone());
        let (id, inbox) = (endpoint.id(), endpoint.shared().clone());
        let scope = shared.root.child();
        let tool_chain = compose(&shared.tool_mw, &[], shared.tool_terminal.clone());
        let mut cx = Self::for_agent(id, Lineage::root(), 0, scope, shared, inbox, tool_chain);
        Arc::get_mut(&mut cx.inner).expect("a new Cx is unshared")._endpoint = Some(endpoint);
        cx
    }
}

/// Whether `E` is one of the durable events only the runtime records.
fn is_core_event<E: Event>() -> bool {
    let id = TypeId::of::<E>();
    [
        TypeId::of::<AgentSpawned>(),
        TypeId::of::<crate::ContextCheckpoint>(),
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
