use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::cancel::CancelScope;
use crate::content::Content;
use crate::content::text_content;
use crate::error::CancelCause;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::event::Custom;
use crate::event::CustomEvent;
use crate::event::ToolCallCompleted;
use crate::event::ToolCallOrigin;
use crate::event::ToolCallStarted;
use crate::harness::LiveAgent;
use crate::harness::RuntimeShared;
use crate::id::AgentId;
use crate::interrupt::Interrupts;
use crate::lineage::Lineage;
use crate::mailbox::Delivery;
use crate::mailbox::Endpoint;
use crate::mailbox::InboxReservation;
use crate::mailbox::InboxShared;
use crate::mailbox::Requester;
use crate::middleware::Next;
use crate::middleware::ToolCall;
use crate::middleware::ToolCallReq;
use crate::middleware::compose;
use crate::provider::UsageMeter;
use crate::router::AGENT_TASK;
use crate::router::Control;
use crate::router::Owner;
use crate::scope::CallScope;
use crate::scope::SpawnScope;
use crate::spawn::Lifetime;
use crate::subscription::Event;
use crate::subscription::EventBus;
use crate::terminal::run_tool_chain;
use crate::tool::ToolSet;
use crate::tool::ToolValue;
use crate::writer::Writer;

/// An agent's view of the runtime, shared by its policy, middleware, and tools: its identity,
/// cancellation, messaging, events, and sub-agent spawning. Cheap to clone.
#[derive(Clone)]
pub struct Cx {
    pub(crate) inner: Arc<CxInner>,
    /// The model call this `Cx` was handed to middleware for.
    call: Option<Arc<CallState>>,
    /// The tool use this `Cx` was handed to a tool call for.
    tool_use: Option<Arc<str>>,
    /// The id of the tool call this `Cx` was handed to: the tool use for a call answering the
    /// model, the [`ToolCallReq::id`] for an invoked one. `None` outside a tool call.
    call_id: Option<Arc<str>>,
    /// The scope of the call this `Cx` was handed to, if it has one; otherwise sub-agents join
    /// the agent's own.
    spawn_scope: Option<SpawnScope>,
    /// How deeply the tool call this `Cx` was handed to is nested (see [`Cx::tool_depth`]); 0
    /// outside one.
    tool_depth: u32,
    /// The token that stops the call this `Cx` was handed to, if that call can be interrupted.
    stop: Option<CancellationToken>,
}

/// One model call: its id within the agent, the attempts the model terminal has made at it, and
/// the text its latest attempt has streamed.
pub(crate) struct CallState {
    id: u64,
    attempts: AtomicU32,
    /// The latest attempt started, and the text it has streamed so far.
    streamed: parking_lot::Mutex<(u32, String)>,
}

impl CallState {
    /// Add `text`, streamed by `attempt`, unless a later attempt has started.
    pub(crate) fn streamed(&self, attempt: u32, text: &str) {
        let mut streamed = self.streamed.lock();
        if streamed.0 == attempt {
            streamed.1.push_str(text);
        }
    }

    /// The text the latest attempt streamed.
    pub(crate) fn take_streamed(&self) -> String {
        std::mem::take(&mut self.streamed.lock().1)
    }
}

pub(crate) struct CxInner {
    pub(crate) info: Arc<AgentInfo>,
    /// What this run's model calls have used, shared with the agent's handle.
    pub(crate) usage: Arc<UsageMeter>,
    pub(crate) scope: CancelScope,
    /// The sub-agents it spawns, cancelled and waited for when it finishes.
    pub(crate) children: SpawnScope,
    /// Fixed the first time it is read after the agent is cancelled.
    pub(crate) cause: OnceLock<CancelCause>,
    pub(crate) events: Arc<EventBus>,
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

/// Who an agent is: its id, its [`name`](crate::Agent::name), its ancestors, and what ends it.
pub(crate) struct AgentInfo {
    pub(crate) id: AgentId,
    pub(crate) name: Option<String>,
    pub(crate) lineage: Lineage,
    pub(crate) lifetime: Lifetime,
}

impl AgentInfo {
    pub(crate) fn new(
        id: AgentId,
        name: Option<String>,
        lineage: Lineage,
        lifetime: Lifetime,
    ) -> Self {
        Self { id, name, lineage, lifetime }
    }

    /// The agent as listed, `waiting_for_input` saying whether it waits for input.
    pub(crate) fn live(&self, waiting_for_input: bool) -> LiveAgent {
        LiveAgent {
            id: self.id,
            name: self.name.clone(),
            lineage: self.lineage.clone(),
            lifetime: self.lifetime,
            waiting_for_input,
        }
    }
}

impl Cx {
    /// A `Cx` for a new agent whose turn counter starts at `turn`.
    pub(crate) fn for_agent(
        info: Arc<AgentInfo>,
        usage: Arc<UsageMeter>,
        turn: u32,
        scope: CancelScope,
        runtime: Arc<RuntimeShared>,
        inbox: Arc<InboxShared>,
        tool_chain: Next<ToolCall>,
    ) -> Self {
        Self {
            inner: Arc::new(CxInner {
                info,
                usage,
                children: SpawnScope::new(scope.child()),
                interrupts: Arc::new(Interrupts::new(scope.token(), inbox.clone())),
                scope,
                cause: OnceLock::new(),
                events: runtime.events.clone(),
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
            call_id: None,
            spawn_scope: None,
            tool_depth: 0,
            stop: None,
        }
    }

    /// What other code can do to this agent through the router.
    pub(crate) fn control(&self) -> Control {
        Control {
            scope: self.inner.scope.clone(),
            interrupts: self.inner.interrupts.clone(),
            info: self.inner.info.clone(),
        }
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
        let streamed = parking_lot::Mutex::new((0, String::new()));
        let call = Arc::new(CallState { id, attempts: AtomicU32::new(0), streamed });
        let cx = Cx {
            call: Some(call),
            tool_use: None,
            call_id: None,
            spawn_scope: None,
            ..self.clone()
        };
        (Cx { tool_depth: 0, ..cx }, id)
    }

    /// A `Cx` for the tool call answering tool use `id`.
    pub(crate) fn for_tool_use(&self, id: &str) -> Cx {
        let id: Arc<str> = id.into();
        let cx = Cx {
            call: None,
            tool_use: Some(id.clone()),
            call_id: Some(id),
            spawn_scope: None,
            ..self.clone()
        };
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
    /// attempt number, counting this one, which becomes the call's latest attempt. `(0, 1)`
    /// outside a model call.
    pub(crate) fn next_attempt(&self) -> (u64, u32) {
        let Some(call) = &self.call else { return (0, 1) };
        let mut streamed = call.streamed.lock();
        let attempt = call.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        *streamed = (attempt, String::new());
        (call.id, attempt)
    }

    /// The model call this `Cx` was handed to middleware for.
    pub(crate) fn call_state(&self) -> Option<&Arc<CallState>> {
        self.call.as_ref()
    }

    /// The id of the tool use this `Cx` was handed to a tool for; `None` outside a tool call. A
    /// sub-agent spawned with this `Cx` records it in
    /// [`AgentSpawned::tool_use`](crate::event::AgentSpawned::tool_use).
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
        self.inner.info.id
    }

    /// This agent's [`name`](crate::Agent::name), if it has one.
    pub fn agent_name(&self) -> Option<&str> {
        self.inner.info.name.as_deref()
    }

    /// This agent's ancestors, nearest first.
    pub fn lineage(&self) -> &Lineage {
        &self.inner.info.lineage
    }

    /// The lineage of a child of this agent, which sub-agents spawned with [`Cx::spawn`] get.
    pub(crate) fn child_lineage(&self) -> Lineage {
        self.inner.info.lineage.child(self.inner.info.id)
    }

    /// Turns this agent has completed, counting model replies: the assistant messages it has
    /// appended over its life, including those before a resume and those a context checkpoint
    /// has since removed from its history. A model call in progress attempts turn `turn() + 1`; one
    /// that fails counts nothing.
    pub fn turn(&self) -> u32 {
        self.inner.turn.load(Ordering::SeqCst)
    }

    /// A token that tells code holding this `Cx` to stop. It is cancelled with the agent and its
    /// ancestors, and, for a `Cx` handed to a model call, context update or tool call, including
    /// one made with [`invoke_tool`](Self::invoke_tool), when that call ends or is interrupted
    /// ([`interrupt`](Self::interrupt)). Each call returns a new child token: cancelling it stops
    /// only work derived from it, never the agent or the call. Cancel an agent with
    /// [`cancel`](Self::cancel).
    pub fn cancel_token(&self) -> CancellationToken {
        match &self.stop {
            Some(stop) => stop.child_token(),
            None => self.inner.scope.token.child_token(),
        }
    }

    /// Cancel agent `to`, which may be this agent, and its descendants, as
    /// [`AgentHandle::cancel`](crate::AgentHandle::cancel) does. Fails with
    /// [`Error::Unreachable`] when no agent is running at `to`.
    pub fn cancel(&self, to: AgentId) -> Result<()> {
        self.inner.rt.router.cancel(to)
    }

    /// Interrupt the work agent `to`, which may be this agent, has in progress, without ending
    /// the agent, as [`AgentHandle::interrupt`](crate::AgentHandle::interrupt) does with `note`.
    /// Fails with [`Error::Unreachable`] when no agent is running at `to`.
    pub fn interrupt(&self, to: AgentId, note: Option<Content>) -> Result<()> {
        self.inner.rt.router.interrupt(to, note)
    }

    /// Why this agent was cancelled; `None` while it is not. The cause is
    /// [`CancelCause::Cancelled`] if this agent or an ancestor was cancelled on purpose, or the
    /// call it was spawned under ended, [`CancelCause::ParentFinished`] if the agent it belongs
    /// to finished, and [`CancelCause::ShutDown`] if only the runtime's shutdown cancelled it.
    /// Whichever reached the agent first is the cause. The cause is fixed the first time it is read
    /// after the cancel.
    pub fn cancel_cause(&self) -> Option<CancelCause> {
        if !self.inner.scope.is_cancelled() {
            return None;
        }
        Some(*self.inner.cause.get_or_init(|| match self.inner.scope.cause() {
            Some(cause) => cause,
            None if self.inner.rt.is_shutting_down() => CancelCause::ShutDown,
            None => CancelCause::Cancelled,
        }))
    }

    /// The agents running in this agent's runtime. See
    /// [`Harness::live_agents`](crate::Harness::live_agents).
    pub fn live_agents(&self) -> Vec<LiveAgent> {
        self.inner.rt.router.live_agents()
    }

    /// Reserve an inbox for an agent this agent will spawn. See [`InboxReservation`].
    pub fn reserve_inbox(&self) -> InboxReservation {
        self.inner.rt.reserve_inbox()
    }

    /// Reserve an inbox under `id` for an agent this agent will spawn. See
    /// [`Harness::reserve_inbox_at`](crate::Harness::reserve_inbox_at).
    pub fn reserve_inbox_at(&self, id: AgentId) -> Result<InboxReservation> {
        self.inner.rt.reserve_inbox_at(id)
    }

    /// Send `content` to agent or endpoint `to`, attributed to this agent. Fails with
    /// [`Error::Unreachable`] when nothing at `to` accepts deliveries.
    pub fn send(&self, to: AgentId, content: Content) -> Result<()> {
        let delivery = Delivery::new(self.agent_id(), content, None, false);
        self.inner.rt.router.deliver(to, delivery)
    }

    /// Close the inbox of agent or endpoint `to`, which may be this agent, so it takes no more
    /// input: what is queued there is still received, then receiving fails with
    /// [`Error::Closed`], and later sends to `to` fail. What an agent does then is up to its
    /// policy; [`AgentHandle::cancel`](crate::AgentHandle::cancel) stops it at once. Closing an
    /// inbox that is already closed succeeds. Fails with [`Error::Unreachable`] when nothing is
    /// registered at `to`.
    pub fn close_inbox(&self, to: AgentId) -> Result<()> {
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

    /// Answer `to` with `content`. Fails with [`Error::NotARequest`] if its sender did not ask for
    /// a reply and [`Error::RequestWithdrawn`] if the sender has stopped waiting.
    pub fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        crate::mailbox::reply(&self.inner.rt.router, self.agent_id(), to, Ok(content))
    }

    /// Answer `to` with `error`: the requester's `request` fails with [`Error::ErrorReply`]
    /// holding it. Fails as [`reply`](Self::reply) does.
    ///
    /// Replying with the error of work that [`Error::Cancelled`] or [`Error::ShutDown`] stopped
    /// gives the requester an `ErrorReply` holding it; without the reply it fails with
    /// [`Error::NoReply`] once this agent finishes.
    pub fn reply_error(&self, to: &Delivery, error: Error) -> Result<()> {
        crate::mailbox::reply(&self.inner.rt.router, self.agent_id(), to, Err(error))
    }

    /// Wait until this agent's inbox holds a delivery, consuming nothing. Fails with
    /// [`Error::Closed`] once the inbox is closed and drained, and with [`Error::Cancelled`] if
    /// this agent is cancelled first. Through the agent's own `Cx`, as its policy holds, it is a
    /// wait for input and fails with [`Error::Interrupted`] as
    /// [`Session::recv`](crate::Session::recv) does.
    pub async fn wait_for_delivery(&self) -> Result<()> {
        let ready = self.inner.inbox.wait_for_delivery();
        if self.is_agents_own() {
            return self.wait_for_input(ready).await;
        }
        tokio::select! {
            biased;
            _ = self.inner.scope.token.cancelled() => Err(Error::Cancelled),
            ready = ready => ready,
        }
    }

    /// Run `wait`, a wait of this agent's policy for input, as
    /// [`Session::recv`](crate::Session::recv) describes.
    pub(crate) async fn wait_for_input<T>(
        &self,
        wait: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let interrupts = &self.inner.interrupts;
        let (work, _waiting) = interrupts.wait()?;
        tokio::select! {
            biased;
            _ = self.inner.scope.token.cancelled() => Err(Error::Cancelled),
            _ = work.token.cancelled() => {
                interrupts.end(&work);
                Err(Error::Interrupted)
            }
            ready = wait => ready,
        }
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

    /// Call the tool `name` from `tools` with `input` through this agent's tool chain, as a tool
    /// answering the model is called, and return its result, so a tool can call other tools.
    /// Tool middleware sees the call, with a fresh [`id`](ToolCallReq::id) and a `Cx` whose
    /// [`tool_depth`](Self::tool_depth) is one more than this one's if a tool makes it, and 0
    /// otherwise, and which keeps this one's [`tool_use_id`](Self::tool_use_id). The call is not
    /// part of the history: nothing is appended or journaled for it. Subscribers see a
    /// [`ToolCallStarted`](crate::event::ToolCallStarted) and a
    /// [`ToolCallCompleted`](crate::event::ToolCallCompleted) with origin
    /// [`ToolCallOrigin::Invoked`], whose `parent` is the id of the tool call this `Cx` was
    /// handed to; a call dropped before it finishes completes as `cancelled`, and one made
    /// after the caller was cancelled sends neither. A caller outside a tool, such as a policy,
    /// converts a failure to its own error: a cancellation into [`Error`] with
    /// `From<CancelCause>`, and a failure as it sees fit.
    ///
    /// As for any tool call, a panic fails the call and sub-agents the tool spawns end with the
    /// call. Fails with [`CancelCause::Cancelled`](crate::CancelCause::Cancelled) as soon as the
    /// agent is cancelled or the call this `Cx` belongs to ends, and that call waits for the
    /// returned future to finish or be dropped, even when it runs on a task of its own.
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
        let stop = self.cancel_token();
        let id = format!("invoke-{}", uuid::Uuid::new_v4());
        let cx = Cx {
            call: None,
            call_id: Some(id.as_str().into()),
            tool_depth,
            stop: Some(stop.clone()),
            ..self.clone()
        };
        let (cx, scope) = cx.scoped();
        let origin =
            ToolCallOrigin::Invoked { parent_call: self.call_id.as_deref().map(Into::into) };
        self.telemetry(ToolCallStarted {
            agent: self.agent_id(),
            tool_use: id.clone(),
            name: name.to_string(),
            input: input.clone(),
            origin: origin.clone(),
        });
        let mut completed = InvokeCompletion {
            events: self.inner.events.clone(),
            event: Some(ToolCallCompleted {
                agent: self.agent_id(),
                tool_use: id.clone(),
                name: name.to_string(),
                content: text_content("cancelled"),
                is_error: true,
                origin,
            }),
        };
        let req = ToolCallReq { id, name: name.to_string(), input, tools, cx };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled.into()),
            result = run_tool_chain(self.inner.tool_chain.clone(), req) => result,
        };
        stop.cancel();
        scope.close().await;
        completed.finish(&result);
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
    /// cancels, but no session or policy. Requests made through it
    /// receive their replies. Its id is unregistered when the last clone drops.
    ///
    /// The test agent is a root agent. Sub-agents spawned from this `Cx` have it as their parent.
    /// The `Cx` stands for a tool call that lasts as long as the test agent, so a sub-agent
    /// spawned with [`Lifetime::Call`](crate::Lifetime::Call) or
    /// [`Lifetime::Agent`](crate::Lifetime::Agent) ends when the test agent is cancelled. The
    /// test agent does not appear in the event log unless a tool emits or records events on its
    /// behalf.
    /// To exchange deliveries with agents from outside any agent, use
    /// [`Harness::endpoint`](crate::Harness::endpoint).
    pub fn for_test(harness: &crate::harness::Harness) -> Self {
        let shared = harness.shared.clone();
        let endpoint = Endpoint::new(shared.router.clone());
        let (id, inbox) = (endpoint.id(), endpoint.shared().clone());
        let scope = shared.root.child();
        let tool_chain = compose(&shared.tool_mw, &[], shared.tool_terminal.clone());
        let info = Arc::new(AgentInfo::new(id, None, Lineage::root(), Lifetime::Detached));
        let usage = Arc::new(UsageMeter::new(None));
        let mut cx = Self::for_agent(info, usage, 0, scope, shared.clone(), inbox, tool_chain);
        cx.spawn_scope = Some(cx.inner.children.clone());
        shared.router.set_owner(id, Owner::Agent(cx.control()));
        Arc::get_mut(&mut cx.inner).expect("a new Cx is unshared")._endpoint = Some(endpoint);
        cx
    }
}

/// Sends an invoked call's [`ToolCallCompleted`] once: from its result, or as `cancelled` if the
/// call is dropped first.
struct InvokeCompletion {
    events: Arc<EventBus>,
    event: Option<ToolCallCompleted>,
}

impl InvokeCompletion {
    fn finish(&mut self, result: &Result<ToolValue, ToolError>) {
        let Some(mut event) = self.event.take() else { return };
        (event.content, event.is_error) = match result {
            Ok(value) => (value.clone().into_content(), false),
            Err(ToolError::Failed(value)) => (value.clone().into_content(), true),
            Err(error @ ToolError::Cancelled(_)) => (text_content(error.to_string()), true),
        };
        self.events.emit(Arc::new(event.into()));
    }
}

impl Drop for InvokeCompletion {
    fn drop(&mut self) {
        if let Some(event) = self.event.take() {
            self.events.emit(Arc::new(event.into()));
        }
    }
}

impl std::fmt::Debug for Cx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cx")
            .field("agent_id", &self.inner.info.id)
            .field("lineage", &self.inner.info.lineage)
            .field("turn", &self.turn())
            .finish()
    }
}
