use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::cancel::CancelScope;
use crate::content::Content;
use crate::error::Error;
use crate::error::Result;
use crate::error::Stop;
use crate::error::ToolError;
use crate::event::Custom;
use crate::event::CustomEvent;
use crate::event::Event;
use crate::event_bus::EventBus;
use crate::id::AgentId;
use crate::interrupt::Interrupts;
use crate::lineage::Lineage;
use crate::mailbox::Delivery;
use crate::mailbox::Endpoint;
use crate::mailbox::InboxShared;
use crate::mailbox::Mailbox;
use crate::mailbox::Requester;
use crate::middleware::Next;
use crate::middleware::ToolCall;
use crate::middleware::ToolCallReq;
use crate::middleware::compose;
use crate::router::AGENT_TASK;
use crate::router::Control;
use crate::router::Owner;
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
    /// How deeply the tool call this `Cx` was handed to is nested (see [`Cx::tool_depth`]); 0
    /// outside one.
    tool_depth: u32,
    /// The token that stops the call this `Cx` was handed to, if that call can be interrupted.
    stop: Option<CancellationToken>,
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
    pub(crate) cause: OnceLock<Stop>,
    pub(crate) events: Arc<EventBus>,
    pub(crate) extensions: Extensions,
    pub(crate) rt: Arc<RuntimeShared>,
    pub(crate) turn: AtomicU32,
    pub(crate) interrupts: Arc<Interrupts>,
    /// The id of the agent's latest model call.
    calls: AtomicU64,
    pub(crate) inbox: Arc<InboxShared>,
    pub(crate) writer: Writer,
    /// The agent's tool chain, which its tool calls and [`invoke_tool`](Cx::invoke_tool) run.
    pub(crate) tool_chain: Next<ToolCall>,
    /// The registration of a [`for_test`](Cx::for_test) `Cx`, released with its last clone.
    _endpoint: Option<Endpoint>,
}

/// Who an agent is: its id, its [`name`](crate::Agent::name), and its ancestors.
pub(crate) struct Identity {
    pub(crate) id: AgentId,
    pub(crate) name: Option<String>,
    pub(crate) lineage: Lineage,
}

impl Cx {
    /// A `Cx` for a new agent whose turn counter starts at `turn`. Every agent sees the runtime's
    /// extensions.
    pub(crate) fn for_agent(
        Identity { id: agent_id, name, lineage }: Identity,
        turn: u32,
        scope: CancelScope,
        runtime: Arc<RuntimeShared>,
        inbox: Arc<InboxShared>,
        tool_chain: Next<ToolCall>,
    ) -> Self {
        Self {
            inner: Arc::new(CxInner {
                agent_id,
                name,
                lineage,
                children: SpawnScope::new(scope.child()),
                interrupts: Arc::new(Interrupts::new(scope.token())),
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
            stop: None,
        }
    }

    /// What other code can do to this agent through the router.
    pub(crate) fn control(&self) -> Control {
        Control { scope: self.inner.scope.clone(), interrupts: self.inner.interrupts.clone() }
    }

    /// This `Cx`, for a call that `stop` stops.
    pub(crate) fn stopped_by(self, stop: CancellationToken) -> Cx {
        Cx { stop: Some(stop), ..self }
    }

    /// Whether this is the agent's own `Cx`, as its policy holds, rather than one handed to a
    /// call.
    pub(crate) fn is_agents_own(&self) -> bool {
        self.call.is_none() && self.tool_use.is_none() && self.spawn_scope.is_none()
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

    /// Turns this agent has completed, counting model replies: the assistant messages it has
    /// appended over its life, including those before a resume and those a context checkpoint
    /// has since removed from its history. A model call in progress attempts turn `turn() + 1`; one
    /// that fails counts nothing.
    pub fn turn(&self) -> u32 {
        self.inner.turn.load(Ordering::SeqCst)
    }

    /// The token that tells code holding this `Cx` to stop. It is cancelled with the agent and its
    /// ancestors, and, for a `Cx` handed to a model call, context update or tool call, including
    /// one made with [`invoke_tool`](Self::invoke_tool), when that call ends or is interrupted
    /// ([`interrupt`](Self::interrupt)); cancelling such a call's token stops only that call.
    /// Cancelling the agent's own token directly records no cause: the agent then counts as
    /// cancelled only if the runtime is not shutting down when the cause is first read, and as
    /// shut down otherwise. Use [`cancel`](Self::cancel) instead.
    pub fn cancel_token(&self) -> CancellationToken {
        match &self.stop {
            Some(stop) => stop.clone(),
            None => self.inner.scope.token(),
        }
    }

    /// Cancel agent `to`, which may be this agent, and its descendants, as
    /// [`AgentHandle::cancel`](crate::AgentHandle::cancel) does. Fails with
    /// [`Error::UnknownAgent`] when no agent is running at `to`.
    pub fn cancel(&self, to: AgentId) -> Result<()> {
        self.inner.rt.router.cancel(to)
    }

    /// Interrupt the work agent `to`, which may be this agent, has in progress, without ending
    /// the agent, as [`AgentHandle::interrupt`](crate::AgentHandle::interrupt) does. Fails with
    /// [`Error::UnknownAgent`] when no agent is running at `to`.
    pub fn interrupt(&self, to: AgentId) -> Result<()> {
        self.inner.rt.router.interrupt(to)
    }

    /// Why this agent was cancelled; `None` while it is not. The cause is
    /// [`Stop::Cancelled`] if this agent or an ancestor was cancelled on purpose, or the call it
    /// was spawned under ended, [`Stop::ParentFinished`] if the agent it belongs to finished, and
    /// [`Stop::ShutDown`] if only the runtime's shutdown cancelled it. Whichever reached the
    /// agent first is the cause. A token cancelled directly counts as a cancel unless the runtime
    /// is shutting down. The cause is fixed the first time it is read after the cancel.
    pub fn cancel_cause(&self) -> Option<Stop> {
        if !self.inner.scope.is_cancelled() {
            return None;
        }
        Some(*self.inner.cause.get_or_init(|| match self.inner.scope.cause() {
            Some(cause) => cause,
            None if self.inner.rt.is_shutting_down() => Stop::ShutDown,
            None => Stop::Cancelled,
        }))
    }

    /// Reserve an inbox for an agent this agent will spawn. See [`Mailbox`].
    pub fn mailbox(&self) -> Mailbox {
        self.inner.rt.mailbox()
    }

    /// Send `content` to agent or endpoint `to`, attributed to this agent. Fails with
    /// [`Error::UnknownAgent`] when nothing at `to` accepts deliveries.
    pub fn send(&self, to: AgentId, content: Content) -> Result<()> {
        let delivery = Delivery::new(self.agent_id(), content, None, None);
        self.inner.rt.router.deliver(to, delivery)
    }

    /// Close the inbox of agent or endpoint `to`, which may be this agent, so it takes no more
    /// input: what is queued there is still received, then receiving fails with
    /// [`Error::Closed`], and later sends to `to` fail. What an agent does then is up to its
    /// policy; [`AgentHandle::cancel`](crate::AgentHandle::cancel) stops it at once. Closing an
    /// inbox that is already closed succeeds. Fails with [`Error::UnknownAgent`] when nothing is
    /// registered at `to`.
    pub fn close(&self, to: AgentId) -> Result<()> {
        self.inner.rt.router.close(to)
    }

    /// Send `content` to `to` and wait up to `timeout` for the recipient to answer with
    /// [`Cx::reply`]. Pass [`Duration::MAX`] to wait as long as the recipient runs. The request
    /// is queued when the returned future is first polled. The reply is handed straight to this
    /// call and never enters this agent's inbox. Closing this agent's inbox does not affect a
    /// request in flight.
    ///
    /// Fails with [`Error::NoReply`] if the recipient stops without replying,
    /// [`Error::ErrorReply`] if it answers with [`reply_error`](Self::reply_error),
    /// [`Error::TimedOut`] once `timeout` expires, [`Error::Cancelled`] if this agent is
    /// cancelled, and [`Error::Closed`] if this agent finishes first. A reply that arrives after
    /// the request failed is refused, and its sender's `reply` fails with
    /// [`Error::RequestWithdrawn`]. Fails at once with [`Error::RequestToSelf`] when `to` is this
    /// agent, and with [`Error::RequestCycle`] when it would close a cycle of waiting agents, as
    /// that error defines waiting.
    pub async fn request(
        &self,
        to: AgentId,
        content: Content,
        timeout: Duration,
    ) -> Result<Delivery> {
        if to == self.agent_id() {
            return Err(Error::RequestToSelf);
        }
        let cancel = &self.inner.scope.token;
        let id = self.agent_id();
        let blocks = AGENT_TASK.try_with(|agent| *agent == id).unwrap_or(false);
        let me = Requester::Agent { id, cancel, blocks };
        crate::mailbox::request(me, &self.inner.inbox, &self.inner.rt.router, to, content, timeout)
            .await
    }

    /// Answer `to` with `content`. Fails with [`Error::NoReplyTo`] if its sender did not ask for a
    /// reply and [`Error::RequestWithdrawn`] if the sender has stopped waiting.
    pub fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        crate::mailbox::reply(&self.inner.rt.router, self.agent_id(), to, content, false)
    }

    /// Answer `to` with an error: the requester's `request` fails with [`Error::ErrorReply`]
    /// holding `message`. Fails as [`reply`](Self::reply) does.
    ///
    /// The requester sees only `message`. Replying with the error of work that
    /// [`Error::Cancelled`] or [`Error::ShutDown`] stopped gives the requester an `ErrorReply`;
    /// without the reply it fails with [`Error::NoReply`] once this agent finishes.
    pub fn reply_error(&self, to: &Delivery, message: impl Into<String>) -> Result<()> {
        let content = crate::content::text_content(message);
        crate::mailbox::reply(&self.inner.rt.router, self.agent_id(), to, content, true)
    }

    /// Wait until this agent's inbox holds a delivery, consuming nothing. Fails with
    /// [`Error::Closed`] once the inbox is closed and drained, and with [`Error::Cancelled`] if
    /// this agent is cancelled first. Through the agent's own `Cx`, as its policy holds, the wait
    /// starts a new unit of interruptible work, as [`Session::recv`](crate::Session::recv) does.
    pub async fn wait_for_delivery(&self) -> Result<()> {
        let ready = tokio::select! {
            biased;
            _ = self.inner.scope.token.cancelled() => Err(Error::Cancelled),
            ready = self.inner.inbox.wait_for_delivery() => ready,
        };
        if self.is_agents_own() {
            self.inner.interrupts.restart();
        }
        ready
    }

    /// Send `event` to subscribers as telemetry: a [`Custom`] event of this agent, never
    /// journaled. Fails with [`Error::Serde`] if `event` cannot be represented as JSON.
    pub fn emit<E: CustomEvent>(&self, event: &E) -> Result<()> {
        self.telemetry(self.custom(event, false)?);
        Ok(())
    }

    /// Journal `event` as a durable [`Custom`] event of this agent, then send it to subscribers.
    /// It takes its place in the agent's order: the journal and every subscription see it in the
    /// same position relative to the agent's other durable events. Journal readers get it back
    /// with [`Record::custom`](crate::Record::custom), and the agent's policy, after a resume,
    /// from [`Session::records`](crate::Session::records). Returns once it is journaled; a failed
    /// write is an [`Error::Journal`]. A write that has started completes even if this future is
    /// dropped, as when a cancel stops the calling tool.
    ///
    /// Fails with [`Error::Serde`] if `event` cannot be represented as JSON, and with
    /// [`Error::Closed`] once the agent's `AgentFinished` is recorded.
    pub async fn record<E: CustomEvent>(&self, event: &E) -> Result<()> {
        let event = self.custom(event, true)?;
        self.inner.writer.record(&self.inner.rt, vec![Arc::new(event.into())]).await
    }

    fn custom<E: CustomEvent>(&self, event: &E, durable: bool) -> Result<Custom> {
        let data = serde_json::to_value(event)?;
        Ok(Custom { agent: self.agent_id(), kind: E::KIND.to_string(), data, durable })
    }

    /// Send an event the runtime built for this agent.
    pub(crate) fn telemetry(&self, event: impl Into<Event>) {
        self.inner.events.emit(Arc::new(event.into()));
    }

    /// The runtime extension of type `T`, registered with
    /// [`HarnessBuilder::extension`](crate::HarnessBuilder::extension).
    pub fn extension<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner.extensions.get::<T>()
    }

    /// Call the tool `name` from `tools` with `input` through this agent's tool chain, as a tool
    /// answering the model is called, and return its result, so a tool can call other tools.
    /// Tool middleware sees the call, with a fresh [`id`](ToolCallReq::id) and a `Cx` whose
    /// [`tool_depth`](Self::tool_depth) is one more than this one's if a tool makes it, and 0
    /// otherwise, and which keeps this one's [`tool_use_id`](Self::tool_use_id). The call is not
    /// part of the history: nothing is appended or journaled for it, and no tool-call events
    /// are sent. A caller outside a tool, such as a policy, converts a failure to its own
    /// error: a stop into [`Error`] with `From<Stop>`, and a failure as it sees fit.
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
        let stop = self.cancel_token().child_token();
        let cx = Cx { call: None, tool_depth, stop: Some(stop.clone()), ..self.clone() };
        let (cx, scope) = cx.scoped();
        let req = ToolCallReq {
            id: format!("invoke-{}", uuid::Uuid::new_v4()),
            name: name.to_string(),
            input,
            tools,
            cx,
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled.into()),
            result = run_tool_chain(self.inner.tool_chain.clone(), req) => result,
        };
        stop.cancel();
        scope.close().await;
        result
    }

    /// Begin spawning a sub-agent of this agent under `lifetime`, which says what ends it: its
    /// lineage is this agent's [`lineage`](Self::lineage) with this agent prepended.
    ///
    /// Fails at [`execute`](crate::SpawnBuilder::execute) with [`Error::InvalidSpawn`] for
    /// [`Lifetime::Call`](crate::Lifetime::Call) through the agent's own `Cx`, and, for a call or
    /// agent that has ended, with [`Error::Cancelled`], or [`Error::ShutDown`] if the runtime's
    /// shutdown ended it.
    ///
    /// Configure the returned builder with
    /// [`prompt`](crate::SpawnBuilder::prompt) or [`seed`](crate::SpawnBuilder::seed), then
    /// [`execute`](crate::SpawnBuilder::execute) it.
    pub fn spawn(
        &self,
        agent: Agent,
        lifetime: crate::spawn::Lifetime,
    ) -> crate::spawn::SpawnBuilder<'_> {
        crate::spawn::SpawnBuilder::sub_agent(self, agent, lifetime)
    }

    /// Build a `Cx` for testing a `Tool` outside an agent. The returned `Cx` belongs to a "test
    /// agent" that never runs: an [`Endpoint`] with a cancel token of its own that shutdown also
    /// cancels, and the runtime's extensions, but no session or policy. Requests made through it
    /// receive their replies. Its id is unregistered when the last clone drops.
    ///
    /// The test agent is a root agent. Sub-agents spawned from this `Cx` have it as their parent.
    /// The `Cx` stands for a tool call that lasts as long as the test agent, so a sub-agent
    /// spawned with [`Lifetime::Call`](crate::Lifetime::Call) or
    /// [`Lifetime::Agent`](crate::Lifetime::Agent) ends when the test agent is cancelled. The
    /// test agent does not appear in the event log unless a tool emits or records events on its
    /// behalf.
    /// To exchange messages with agents from outside any agent, use
    /// [`Harness::endpoint`](crate::Harness::endpoint).
    pub fn for_test(harness: &crate::runtime::Harness) -> Self {
        let shared = harness.shared.clone();
        let endpoint = Endpoint::new(shared.router.clone());
        let (id, inbox) = (endpoint.id(), endpoint.shared().clone());
        let scope = shared.root.child();
        let tool_chain = compose(&shared.tool_mw, &[], shared.tool_terminal.clone());
        let identity = Identity { id, name: None, lineage: Lineage::root() };
        let mut cx = Self::for_agent(identity, 0, scope, shared.clone(), inbox, tool_chain);
        cx.spawn_scope = Some(cx.inner.children.clone());
        shared.router.set_owner(id, Owner::Agent(cx.control()));
        Arc::get_mut(&mut cx.inner).expect("a new Cx is unshared")._endpoint = Some(endpoint);
        cx
    }
}

/// A type map of shared values, one per type.
#[derive(Default, Clone)]
pub(crate) struct Extensions {
    map: Arc<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Extensions {
    /// Store `value`, replacing any value of the same type.
    pub(crate) fn insert<T: Send + Sync + 'static>(&mut self, value: T) {
        let map = Arc::make_mut(&mut self.map);
        map.insert(TypeId::of::<T>(), Arc::new(value));
    }

    /// The value of type `T`.
    pub(crate) fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.map.get(&TypeId::of::<T>()).and_then(|v| v.downcast_ref::<T>())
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
