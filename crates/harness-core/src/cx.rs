use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use harness_kernel::CallId;
use harness_kernel::Input;
use harness_kernel::Receive;
use harness_kernel::Ticket;
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::ask::Requester;
use crate::ask::reply;
use crate::ask::request;
use crate::call_agent::CallAgentBuilder;
use crate::call_agent::call_agent_id;
use crate::content::Content;
use crate::content::text_content;
use crate::depth::MAX_DEPTH;
use crate::depth::checked_content;
use crate::depth::dismantle;
use crate::depth::fits;
use crate::depth::to_value;
use crate::driver::Asked;
use crate::driver::Body;
use crate::driver::Driver;
use crate::driver::Facts;
use crate::driver::ROOT;
use crate::driver::ScopeId;
use crate::driver::answer;
use crate::driver::checked_value;
use crate::error::CancelCause;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::error::ToolErrorKind;
use crate::event::Custom;
use crate::event::CustomEvent;
use crate::event::ToolCallCompleted;
use crate::event::ToolCallOrigin;
use crate::event::ToolCallStarted;
use crate::harness::Harness;
use crate::harness::LiveAgent;
use crate::harness::RuntimeShared;
use crate::id::AgentId;
use crate::interrupt::Interrupting;
use crate::lineage::Lineage;
use crate::mailbox::Delivery;
use crate::mailbox::DeliveryId;
use crate::mailbox::InboxReservation;
use crate::middleware::ToolCallReq;
use crate::middleware::compose;
use crate::provider::UsageMeter;
use crate::router::AGENT_TASK;
use crate::router::Route;
use crate::spawn::Lifetime;
use crate::spawn::ResumeBuilder;
use crate::spawn::SpawnBuilder;
use crate::subscription::Event;
use crate::terminal::run_tool_chain;
use crate::tool::ToolSet;
use crate::tool::ToolValue;
use crate::watched::Stop;

/// An agent's view of the runtime, shared by its policy, middleware, and tools: its identity,
/// cancellation, messaging, events, timers, and sub-agent spawning. Cheap to clone.
#[derive(Clone)]
pub struct Cx {
    inner: Arc<CxInner>,
    /// It is the agent's own, as its policy holds, rather than one handed to a call.
    own: bool,
    /// The model call this `Cx` was handed to middleware for.
    call: Option<Arc<CallState>>,
    /// The tool use this `Cx` was handed to a tool call for.
    tool_use: Option<Arc<str>>,
    /// The id of the tool call this `Cx` was handed to: the tool use for a call answering the
    /// model, the [`ToolCallReq::id`] for an invoked one. `None` outside a tool call.
    call_id: Option<Arc<str>>,
    /// The dispatched call this `Cx` was handed to, if it answers the model itself.
    answers: Option<(Ticket, CallId)>,
    /// The scope of the call this `Cx` was handed to, or the agent's own.
    scope: ScopeId,
    /// Fires when that scope stops.
    stop: Arc<Stop>,
    /// How deeply the tool call this `Cx` was handed to is nested (see [`Cx::tool_depth`]); 0
    /// outside one.
    tool_depth: u32,
}

struct CxInner {
    driver: Arc<Driver>,
    facts: Arc<Facts>,
    /// Dropped with the last `Cx` of a [`for_test`](Cx::for_test) agent.
    _test: Option<TestAgent>,
}

/// Ends a [`for_test`](Cx::for_test) agent when it is dropped.
struct TestAgent(Arc<Driver>);

impl Drop for TestAgent {
    fn drop(&mut self) {
        self.0.end_test();
    }
}

/// One model call: its number within the agent, the attempts the model terminal has made at it, and
/// the text its latest attempt has streamed.
pub(crate) struct CallState {
    id: u64,
    /// As in [`ModelCallReq::turn`](crate::middleware::ModelCallReq::turn).
    turn: Option<u32>,
    attempts: AtomicU32,
    /// The latest attempt started, and the text it has streamed so far.
    streamed: parking_lot::Mutex<(u32, String)>,
}

impl CallState {
    /// The call's number, as its events report it.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Add `text`, streamed by `attempt`, unless a later attempt has started.
    pub(crate) fn streamed(&self, attempt: u32, text: &str) {
        let mut streamed = self.streamed.lock();
        if streamed.0 == attempt {
            streamed.1.push_str(text);
        }
    }

    /// Forget what `attempt` streamed: it failed, so its text is part of no reply.
    pub(crate) fn forget(&self, attempt: u32) {
        let mut streamed = self.streamed.lock();
        if streamed.0 == attempt {
            streamed.1.clear();
        }
    }

    /// The text the latest attempt streamed.
    pub(crate) fn take_streamed(&self) -> String {
        std::mem::take(&mut self.streamed.lock().1)
    }
}

impl Cx {
    /// The `Cx` of the agent that `driver` runs, for its policy.
    pub(crate) fn for_agent(driver: &Arc<Driver>, facts: &Arc<Facts>) -> Self {
        let inner = CxInner { driver: driver.clone(), facts: facts.clone(), _test: None };
        Self {
            inner: Arc::new(inner),
            own: true,
            call: None,
            tool_use: None,
            call_id: None,
            answers: None,
            scope: ROOT,
            stop: driver.stopped.clone(),
            tool_depth: 0,
        }
    }

    /// A `Cx` for the tool call that answers tool use `id`, in `scope`, which `stop` stops.
    pub(crate) fn for_tool_use(
        driver: &Arc<Driver>,
        facts: &Arc<Facts>,
        id: &str,
        answers: (Ticket, CallId),
        scope: ScopeId,
        stop: Arc<Stop>,
    ) -> Self {
        let id: Arc<str> = id.into();
        Self {
            own: false,
            tool_use: Some(id.clone()),
            call_id: Some(id),
            answers: Some(answers),
            scope,
            stop,
            ..Self::for_agent(driver, facts)
        }
    }

    /// This `Cx`, the agent's own, for a middleware chain in `scope`, which `stop` stops.
    pub(crate) fn for_chain(&self, scope: ScopeId, stop: Arc<Stop>) -> Self {
        Self { own: false, scope, stop, ..self.clone() }
    }

    /// This `Cx`, for a new model call.
    pub(crate) fn for_call(self, turn: Option<u32>) -> (Self, Arc<CallState>) {
        let id = self.inner.facts.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let streamed = parking_lot::Mutex::new((0, String::new()));
        let call = Arc::new(CallState { id, turn, attempts: AtomicU32::new(0), streamed });
        (Self { call: Some(call.clone()), ..self }, call)
    }

    pub(crate) fn driver(&self) -> &Arc<Driver> {
        &self.inner.driver
    }

    pub(crate) fn facts(&self) -> &Arc<Facts> {
        &self.inner.facts
    }

    pub(crate) fn runtime(&self) -> &Arc<RuntimeShared> {
        &self.inner.driver.rt
    }

    /// Whether this was handed to a tool call, or stands for one.
    pub(crate) fn is_tool_call(&self) -> bool {
        self.call_id.is_some() || self.inner._test.is_some()
    }

    /// Whether this was handed to a call that the agent keeps if it is [`parked`](Self::parked).
    pub(crate) fn keeps_parked(&self) -> bool {
        self.answers.is_some() && self.facts().keep_parked
    }

    /// Whether this is the agent's own `Cx`, as its policy holds, rather than one handed to a
    /// call.
    pub(crate) fn is_agents_own(&self) -> bool {
        self.own
    }

    /// The scope of the call this `Cx` was handed to, or the agent's own.
    pub(crate) fn scope(&self) -> ScopeId {
        self.scope
    }

    /// What tells the call this `Cx` was handed to, or the agent, to stop.
    pub(crate) fn stop(&self) -> &Arc<Stop> {
        &self.stop
    }

    /// The id and turn of the model call this `Cx` belongs to, as reported by its events, and its
    /// next attempt number, counting this one, which becomes the call's latest attempt.
    /// `(0, None, 1)` outside a model call.
    pub(crate) fn next_attempt(&self) -> (u64, Option<u32>, u32) {
        let Some(call) = &self.call else { return (0, None, 1) };
        let mut streamed = call.streamed.lock();
        let attempt = call.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        *streamed = (attempt, String::new());
        (call.id, call.turn, attempt)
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
        self.inner.driver.id
    }

    /// This agent's [`name`](crate::Agent::name), if it has one.
    pub fn agent_name(&self) -> Option<&str> {
        self.inner.facts.name.as_deref()
    }

    /// This agent's ancestors, nearest first.
    pub fn lineage(&self) -> &Lineage {
        &self.inner.facts.lineage
    }

    /// The lineage of a child of this agent, which sub-agents spawned with [`Cx::spawn`] get.
    pub(crate) fn child_lineage(&self) -> Lineage {
        self.inner.facts.lineage.child(self.agent_id())
    }

    /// Turns this agent has completed, counting model replies: the assistant messages it has
    /// appended over its life, including those before a resume and those a context checkpoint
    /// has since removed from its history. A model call in progress attempts turn `turn() + 1`; one
    /// that fails counts nothing.
    pub fn turn(&self) -> u32 {
        self.inner.driver.turn()
    }

    /// A token that tells code holding this `Cx` to stop. It is cancelled with the agent and its
    /// ancestors, and, for a `Cx` handed to a model call, context update or tool call, including
    /// one made with [`invoke_tool`](Self::invoke_tool), when that call ends or is interrupted
    /// ([`interrupt`](Self::interrupt)). That waits for a call that must finish
    /// ([`Tool::must_finish`](crate::Tool::must_finish)), be it that call or one invoked from it:
    /// the token is then cancelled once the call that must finish has ended, which may be after the
    /// one that invoked it has returned. Each call returns a new child token: cancelling it stops
    /// only work derived from it, never the agent or the call. Cancel an agent with
    /// [`cancel`](Self::cancel).
    ///
    /// Tokio's tasks and the combinators of `futures` wait on it safely. The tokens given out for
    /// one call, or for the agent, share a lock that is held while they wake those who wait. So
    /// what a hand-written waker does when a token wakes it is limited:
    ///
    /// - If it polls its task on the spot, that may use the token it waited on, and call into core,
    ///   for a new token too. It may deadlock if it drops any other token that core gave out
    ///   before, or uses one in any other way: always if that is of the same call, and if it is of
    ///   another call or agent, where a waker of that one's does the same to a token of this one's
    ///   as both are cancelled.
    /// - It must not panic: the other tokens of the call may then never be cancelled, and dropping
    ///   one of those may panic.
    /// - It must not wait for a thread that may be stopping the agent or its work, by a cancel, an
    ///   interrupt, a shutdown or the drop of one of core's futures, or using one of the tokens,
    ///   since that thread may wait for the waker to return. So a lock held during any of those
    ///   deadlocks if the waker takes it.
    pub fn cancel_token(&self) -> CancellationToken {
        self.stop.token()
    }

    /// Cancel agent `to`, which may be this agent, and its descendants, as
    /// [`AgentHandle::cancel`](crate::AgentHandle::cancel) does. Fails with
    /// [`Error::Unreachable`] when no agent is running at `to`.
    pub fn cancel(&self, to: AgentId) -> Result<()> {
        self.runtime().router.cancel(to)
    }

    /// Interrupt the work agent `to`, which may be this agent, has in progress, without ending
    /// the agent, as [`AgentHandle::interrupt`](crate::AgentHandle::interrupt) does with `note`.
    /// Fails as it does, and with [`Error::Unreachable`] when no agent is running at `to`.
    pub fn interrupt(&self, to: AgentId, note: Option<Content>) -> Interrupting {
        self.runtime().router.interrupt(to, None, note)
    }

    /// Interrupt the work of agent `to`, which may be this agent, that serves `delivery`, as
    /// [`AgentHandle::interrupt_delivery`](crate::AgentHandle::interrupt_delivery) does with
    /// `note`. Fails as it does, and with [`Error::Unreachable`] when no agent is running at `to`.
    pub fn interrupt_delivery(
        &self,
        to: AgentId,
        delivery: DeliveryId,
        note: Option<Content>,
    ) -> Interrupting {
        self.runtime().router.interrupt(to, Some(delivery), note)
    }

    /// Why this agent was cancelled; `None` while it is not. The cause is
    /// [`CancelCause::Cancelled`] if this agent or an ancestor was cancelled on purpose, or the
    /// call it was spawned under ended, [`CancelCause::ParentFinished`] if the agent it belongs
    /// to finished, and [`CancelCause::ShutDown`] if only the runtime's shutdown cancelled it.
    /// Whichever reached the agent first is the cause. A call that must finish may go on after it.
    pub fn cancel_cause(&self) -> Option<CancelCause> {
        self.inner.driver.stop_cause().map(Into::into)
    }

    /// A timer: a future that completes once `duration` has passed since this call.
    /// [`Duration::MAX`] is a wait that never ends. It runs on the harness's
    /// [`Executor`](crate::Executor), so prefer it to a timer of Tokio's, which a test that brings
    /// a clock of its own cannot drive. It does not end with the agent or the call.
    pub fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send + 'static + use<> {
        self.runtime().executor().sleep(duration)
    }

    /// The agents running in this agent's runtime. See
    /// [`Harness::live_agents`](crate::Harness::live_agents).
    pub fn live_agents(&self) -> Vec<LiveAgent> {
        self.runtime().router.live_agents()
    }

    /// Reserve an inbox for an agent this agent will spawn. See [`InboxReservation`].
    pub fn reserve_inbox(&self) -> InboxReservation {
        self.runtime().reserve_inbox()
    }

    /// Reserve an inbox under `id` for an agent this agent will spawn. See
    /// [`Harness::reserve_inbox_at`](crate::Harness::reserve_inbox_at).
    pub fn reserve_inbox_at(&self, id: AgentId) -> Result<InboxReservation> {
        self.runtime().reserve_inbox_at(id)
    }

    /// Send `content` to agent or endpoint `to`, attributed to this agent, and return its id among
    /// the deliveries `to` accepted. Fails with [`Error::Unreachable`] when nothing at `to` accepts
    /// deliveries, and with [`Error::Failed`] for content that nests more than 127 levels deep.
    pub fn send(&self, to: AgentId, content: Content) -> Result<DeliveryId> {
        let content = checked_content(content, "the content")?;
        self.runtime().router.deliver(to, Delivery::new(self.agent_id(), content))
    }

    /// Close the inbox of agent or endpoint `to`, which may be this agent, so it takes no more
    /// input: what is queued there is still received, then receiving fails with
    /// [`Error::Closed`], and later sends to `to` fail. What an agent does then is up to its
    /// policy; [`AgentHandle::cancel`](crate::AgentHandle::cancel) stops it at once. Closing an
    /// inbox that is already closed succeeds. Fails with [`Error::Unreachable`] when nothing is
    /// registered at `to`.
    pub fn close_inbox(&self, to: AgentId) -> Result<()> {
        self.runtime().router.close(to)
    }

    /// Send `content` to `to` and wait up to `timeout` for the recipient to answer with
    /// [`Cx::reply`]. Pass [`Duration::MAX`] to wait as long as the recipient runs. The request
    /// is queued when the returned future is first polled. The reply is handed straight to this
    /// call and never enters this agent's inbox. Closing this agent's inbox does not affect a
    /// request in flight. Dropping the future withdraws the request, whose answer is then refused.
    ///
    /// Fails with [`Error::NoReply`] if the recipient stops without replying or drops the request
    /// unanswered, [`Error::ErrorReply`] if it answers with [`reply_error`](Self::reply_error),
    /// [`Error::TimedOut`] once `timeout` expires, [`Error::Cancelled`] if this agent is
    /// cancelled, unless a call that must finish makes the request and goes on, and
    /// [`Error::Closed`] if this agent finishes first. A reply that arrives after the request
    /// failed is refused, and its sender's `reply` fails with [`Error::RequestWithdrawn`].
    /// Fails at once, sending nothing, with [`Error::RequestToSelf`] when `to` is this agent,
    /// with [`Error::Closed`] once this agent has finished, with [`Error::Unreachable`] when
    /// nothing at `to` accepts deliveries, with [`Error::RequestCycle`] when it would close a
    /// cycle of waiting agents, as that error defines waiting, and with [`Error::Failed`] for
    /// content that nests more than 127 levels deep.
    pub async fn request(
        &self,
        to: AgentId,
        content: Content,
        timeout: Duration,
    ) -> Result<Delivery> {
        let id = self.agent_id();
        let blocks = AGENT_TASK.try_with(|agent| *agent == id).unwrap_or(false);
        let me = Requester::Agent { driver: &self.inner.driver, scope: &self.stop, blocks };
        request(me, &self.runtime().router, to, content, timeout).await
    }

    /// Answer `to` with `content`. Fails with [`Error::NotARequest`] if its sender did not ask for
    /// a reply, [`Error::RequestWithdrawn`] if the sender has stopped waiting, and
    /// [`Error::Failed`], leaving the request to be answered, for content that nests more than 127
    /// levels deep.
    pub fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        reply(self.agent_id(), to, Ok(content))
    }

    /// Answer `to` with `error`: the requester's `request` fails with [`Error::ErrorReply`]
    /// holding it, or with `error` itself if that is an `ErrorReply`. Fails as
    /// [`reply`](Self::reply) does.
    ///
    /// Replying with the error of work that [`Error::Cancelled`] or [`Error::ShutDown`] stopped
    /// gives the requester an `ErrorReply` holding it; without the reply it fails with
    /// [`Error::NoReply`] once `to` is dropped or this agent finishes.
    pub fn reply_error(&self, to: &Delivery, error: Error) -> Result<()> {
        reply(self.agent_id(), to, Err(error))
    }

    /// Wait until this agent's inbox holds a delivery, consuming nothing. Fails with
    /// [`Error::Closed`] once the inbox is closed and drained or the agent's policy has returned,
    /// with [`Error::Cancelled`] if this agent is cancelled first, and with [`Error::Journal`] once
    /// a write of the agent has failed. Through the agent's own
    /// `Cx`, as its policy holds, it is a wait for input and fails with [`Error::Interrupted`]
    /// as [`Session::recv`](crate::Session::recv) does. The session's history shows the note of
    /// that interrupt once an async method of the session returns, so the first
    /// [`checkpoint_context`](crate::Session::checkpoint_context) after it may be refused with
    /// [`Error::StaleCheckpoint`]. Cancel-safe.
    ///
    /// A policy that selects over a [`Session::step`](crate::Session::step) and this must poll the
    /// step first, as with `biased` in `tokio::select!`: polled before the step begins, this ends
    /// the work on the deliveries received so far.
    pub async fn wait_for_delivery(&self) -> Result<()> {
        let how = if self.own { Receive::Ready } else { Receive::Peek };
        let driver = &self.inner.driver;
        driver.ask(Asked::Receive, Vec::new(), |op, _| Input::Receive { op, how }).await.map(drop)
    }

    /// Send `event` to subscribers as telemetry: a [`Custom`] event of this agent, never
    /// journaled. Fails with [`Error::Serde`] if `event` cannot be represented as JSON, or its JSON
    /// nests more than 127 levels deep, and with [`Error::Closed`] once the agent has finished.
    pub fn emit<E: CustomEvent>(&self, event: &E) -> Result<()> {
        let event = self.custom(event, false)?;
        if self.driver().publish(event) { Ok(()) } else { Err(Error::Closed) }
    }

    /// Journal `event` as a durable [`Custom`] event of this agent, then send it to subscribers.
    /// It takes its place in the agent's order: the journal and every subscription see it in the
    /// same position relative to the agent's other durable events. Journal readers get it back
    /// with [`Record::custom`](crate::Record::custom), and the agent's policy, after a resume,
    /// from [`Session::records`](crate::Session::records). Returns once it is journaled; a failed
    /// write is an [`Error::Journal`]. A write that has started completes even if this future is
    /// dropped, as when a cancel stops the calling tool.
    ///
    /// Fails with [`Error::Serde`] if `event` cannot be represented as JSON, or its JSON nests more
    /// than 127 levels deep, and with [`Error::Closed`] once the agent has finished: its policy has
    /// returned, and so have the calls and sub-agents it started. An agent made by
    /// [`for_test`](Self::for_test) never finishes, and this fails so once a shutdown of the
    /// harness has begun.
    pub async fn record<E: CustomEvent>(&self, event: &E) -> Result<()> {
        let body = Body::Event(self.custom(event, true)?);
        self.inner.driver.record(body)?.await.map(drop)
    }

    /// Run `wait`, a wait for something outside the agent, such as a person's approval or a
    /// sub-agent that is [resumed](Self::resume) if it was started before, with the
    /// tool call this `Cx` was handed to parked: a shutdown of the harness, or the end of the
    /// process, then leaves the call unanswered, and a resumed agent runs it again from the start
    /// when it dispatches its open calls, rather than answering it with `unknown outcome`. A
    /// cancel, an interrupt or a policy that drops its [`dispatch`](crate::Session::dispatch)
    /// ends the wait and answers the call `cancelled`. The agent must have been given
    /// [`keep_parked_calls`](crate::Agent::keep_parked_calls).
    ///
    /// `wait` is first polled once a [`ToolCallParked`](crate::event::ToolCallParked) is journaled,
    /// and this returns its output once a [`ToolCallUnparked`](crate::event::ToolCallUnparked) is.
    /// So a call that is still parked has done nothing the wait guards. Everything it did before
    /// the wait it does again: park before any other effect, and make `wait` one that can be
    /// started again. A call that awaits several things parks around each in turn, or around all of
    /// them at once.
    ///
    /// A call that a resumed agent runs again counts as parked from its start until this returns in
    /// that run. So it must park again before it acts, also if it finds that what it waited for has
    /// come. One that acts without that is still taken to have done nothing: if a shutdown stops it
    /// or the process ends before its result is journaled, the next resumed agent runs it again.
    ///
    /// Fails with [`Error::Failed`] if the agent does not keep parked calls, if the call is parked
    /// already, or if this `Cx` was not handed to a call that answers the model, as one made with
    /// [`invoke_tool`](Self::invoke_tool) does not; with [`Error::Cancelled`] if the call was
    /// stopped; and with [`Error::Journal`] for a failed write.
    ///
    /// Dropping this future ends the wait and unparks the call, but the tool then goes on before
    /// the `ToolCallUnparked` is journaled: if the process stops in between, a resumed agent runs
    /// again a call that may have acted. So put a timeout inside the wait, as in
    /// `cx.parked(timeout(limit, approval))`, whose output is returned only once the event is
    /// journaled, and not around this future.
    pub async fn parked<T>(&self, wait: impl Future<Output = T>) -> Result<T> {
        let Some((dispatch, call)) = self.answers else {
            return Err(Error::Failed("only a tool call that answers the model can park".into()));
        };
        let driver = &self.inner.driver;
        let unpark = |op: Ticket| Input::Unpark { op, dispatch, call };
        let mut parked = Unpark { driver, unpark: Some(unpark), must_finish: None };
        let park = driver.ask(Asked::Park, Vec::new(), |op, _| Input::Park { op, dispatch, call });
        if let Err(error) = park.await {
            // Another wait may have the call parked, which this is not to end.
            parked.unpark = None;
            return Err(error);
        }
        // Until the wait is over, what stops the call stops it at once.
        parked.must_finish = driver.may_stop(self.scope).then_some(self.scope);
        let output = wait.await;
        if parked.must_finish.take().is_some() {
            self.must_finish()?;
        }
        let unpark = parked.unpark.take().expect("only this takes it");
        driver.ask(Asked::Park, Vec::new(), |op, _| unpark(op)).await?;
        Ok(output)
    }

    /// The tool call this `Cx` was handed to must finish. Fails if it is stopped, or is to be.
    pub(crate) fn must_finish(&self) -> Result<()> {
        self.driver().must_finish(self.scope).map_err(|_| Error::Cancelled)
    }

    fn custom<E: CustomEvent>(&self, event: &E, durable: bool) -> Result<Custom> {
        let data = to_value(event)?;
        Ok(Custom { agent: self.agent_id(), kind: E::KIND.to_string(), data, durable })
    }

    /// Send an event the runtime built for this agent, unless the agent has finished.
    pub(crate) fn telemetry(&self, event: impl Into<Event>) {
        self.driver().publish(event);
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
    /// returned future to finish or be dropped, even when it runs on a task of its own. The agent
    /// waits likewise for one made through its own `Cx`, and a
    /// [`shutdown`](crate::Harness::shutdown) for the agent: do not keep the future without
    /// polling it. A tool that
    /// fails with [`ToolError::Cancelled`] while neither has happened, as with the shutdown of
    /// another harness, fails the call with [`ToolError::Failed`].
    pub async fn invoke_tool(
        &self,
        tools: Arc<ToolSet>,
        name: &str,
        input: serde_json::Value,
    ) -> Result<ToolValue, ToolError> {
        if !fits(&input, MAX_DEPTH) {
            dismantle(input);
            return Err(ToolError::message(format!(
                "invalid arguments: they nest more than {MAX_DEPTH} levels deep"
            ))
            .of_kind(ToolErrorKind::InvalidInput));
        }
        let driver = &self.inner.driver;
        let Ok(_held) = driver.hold(self.scope) else { return Err(Error::Cancelled.into()) };
        let (scope, stop) = driver.open_scope(self.scope);
        let id = format!("invoke-{}", uuid::Uuid::new_v4());
        let cx = Cx {
            own: false,
            call: None,
            call_id: Some(id.as_str().into()),
            answers: None,
            scope: scope.id(),
            stop: stop.clone(),
            tool_depth: if self.call_id.is_some() { self.tool_depth + 1 } else { 0 },
            ..self.clone()
        };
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
            driver: driver.clone(),
            event: Some(ToolCallCompleted {
                agent: self.agent_id(),
                tool_use: id.clone(),
                name: name.to_string(),
                content: text_content("cancelled"),
                is_error: true,
                error_kind: Some(ToolErrorKind::Cancelled),
                origin,
            }),
        };
        let req = ToolCallReq { id, name: name.to_string(), input, tools, cx };
        let result = run_tool_chain(&stop, self.inner.facts.tool_chain.clone(), req).await;
        let stopped = stop.signal().is_fired() || driver.stop_cause().is_some();
        scope.close().await;
        let result = match checked_value(result) {
            // It is what the tool heard of another agent or harness.
            Err(ToolError::Cancelled(cause)) if !stopped => {
                Err(ToolError::message(Error::from(cause)))
            }
            result => result,
        };
        completed.finish(&result);
        result
    }

    /// Begin spawning a sub-agent of this agent under `lifetime`, which says what ends it: its
    /// lineage is this agent's [`lineage`](Self::lineage) with this agent prepended.
    ///
    /// Fails at [`execute`](crate::SpawnBuilder::execute) with [`Error::InvalidSpawn`] for
    /// [`Lifetime::Call`](crate::Lifetime::Call) through the agent's own `Cx`. Once what is to end
    /// the sub-agent has ended itself, the call or the agent, it fails with [`Error::Cancelled`],
    /// or [`Error::ShutDown`] if the runtime's shutdown ended it. A
    /// [`Lifetime::Detached`](crate::Lifetime::Detached) sub-agent runs under the runtime, so it
    /// can be spawned through the `Cx` of a call or agent that has ended.
    ///
    /// Configure the returned builder with
    /// [`prompt`](crate::SpawnBuilder::prompt) or [`seed`](crate::SpawnBuilder::seed), then
    /// [`execute`](crate::SpawnBuilder::execute) it.
    pub fn spawn(&self, agent: Agent, lifetime: Lifetime) -> SpawnBuilder<'_> {
        SpawnBuilder::sub_agent(self, agent, lifetime)
    }

    /// The sub-agent `key` of the tool call this `Cx` was handed to, as a builder that
    /// [`run`](CallAgentBuilder::run)s it as `agent` and returns how it ended. It is this agent's
    /// sub-agent for [`Lifetime::Call`](crate::Lifetime::Call).
    ///
    /// The same call gives the same key the same sub-agent, also when a resumed agent runs the call
    /// again after a shutdown or a crash. So a call that does nothing else, of an agent that
    /// [keeps parked calls](crate::Agent::keep_parked_calls), goes on where it was, and its result
    /// is that of one sub-agent that ran to its end. No two calls share one, also if the provider
    /// uses a tool use id again in a later reply. Its id is derived from this agent's id, the
    /// [`turn`](Self::turn), the call's id and `key`, and
    /// [`UnansweredCall::call_agent`](crate::UnansweredCall::call_agent) gives the same to a tool
    /// that recovers the call. `key` tells several sub-agents of one call apart; give a call's only
    /// one any, such as `""`.
    ///
    /// ```
    /// use harness_core::Agent;
    /// use harness_core::Cx;
    /// use harness_core::ToolError;
    ///
    /// async fn delegate(cx: &Cx, agent: Agent, task: &str) -> Result<String, ToolError> {
    ///     let ended = cx.call_agent("", agent).prompt(task).run().await?;
    ///     let answer = ended.result.map_err(ToolError::message)?;
    ///     Ok(answer.text())
    /// }
    /// ```
    ///
    /// A call made with [`invoke_tool`](Self::invoke_tool) has sub-agents of its own, and nothing
    /// runs it again. Outside a tool call, `run` fails with [`Error::InvalidSpawn`].
    pub fn call_agent(&self, key: &str, agent: Agent) -> CallAgentBuilder<'_> {
        let call = self.call_id.as_deref().unwrap_or_default();
        let id = call_agent_id(self.agent_id(), self.turn(), call, key);
        CallAgentBuilder::new(self, id, agent)
    }

    /// Begin resuming `id`, a sub-agent of this agent, from the journal as `agent`, under
    /// `lifetime`, which says what ends it, as for [`spawn`](Self::spawn). It is for
    /// giving one that has finished a new [`prompt`](crate::ResumeBuilder::prompt), and for a
    /// policy that takes back the sub-agents it had before its agent was resumed. For a call to
    /// go on with the sub-agent it started itself, use [`call_agent`](Self::call_agent).
    ///
    /// Fails at [`execute`](crate::ResumeBuilder::execute) as `spawn` does for the lifetime, and
    /// with [`Error::InvalidSpawn`], journaling nothing, when the journal holds `id` with another
    /// lineage than a sub-agent of this agent has, such as a root agent's.
    ///
    /// A sub-agent that has finished is resumed like any other, and its policy decides what it then
    /// does: `harness_policies::Chat` returns the answer it finds without calling the model. One
    /// that finished with [`Error::Cancelled`] is no exception. While its parent's call is
    /// unanswered that is not final: it also finishes so when its parent fails, as when another
    /// runtime has taken the parent over. What stopped the call for good is in the call's result.
    pub fn resume(&self, id: AgentId, agent: Agent, lifetime: Lifetime) -> ResumeBuilder<'_> {
        ResumeBuilder::sub_agent(self, id, agent, lifetime)
    }

    /// Build a `Cx` for testing a `Tool` outside an agent. The returned `Cx` belongs to a "test
    /// agent" that has an inbox and can be cancelled, but no session or policy, and never finishes.
    /// Requests made through it receive their replies. Its id is unregistered when the last clone
    /// drops, once every event it was asked to [`record`](Self::record) by then is journaled.
    ///
    /// The test agent is a root agent. Sub-agents spawned from this `Cx` have it as their parent.
    /// The `Cx` stands for a tool call that lasts as long as the test agent, so a sub-agent
    /// spawned with [`Lifetime::Call`](crate::Lifetime::Call) or
    /// [`Lifetime::Agent`](crate::Lifetime::Agent) is cancelled when the test agent is, or when the
    /// last clone drops. That does not wait for the sub-agent to finish:
    /// [`join`](crate::AgentHandle::join) it, or shut the harness down. The test agent does not
    /// appear in the event log unless a tool emits or records events on its behalf.
    /// To exchange deliveries with agents from outside any agent, use
    /// [`Harness::endpoint`](crate::Harness::endpoint).
    pub fn for_test(harness: &Harness) -> Self {
        let rt = &harness.shared;
        let driver = Driver::new(rt.clone(), AgentId::new());
        let route = Route::Agent(driver.clone());
        rt.router.register(driver.id, route).expect("a fresh id is never registered");
        let facts = Arc::new(Facts {
            name: None,
            lineage: Lineage::root(),
            lifetime: Lifetime::Detached,
            keep_parked: false,
            usage: Arc::new(UsageMeter::new(None)),
            tools: Arc::new(ToolSet::new(Vec::new()).expect("no tools clash")),
            tool_chain: compose(&rt.tool_mw, &[], rt.tool_terminal.clone()),
            calls: AtomicU64::new(0),
        });
        driver.run_as_test(facts.clone());
        let test = TestAgent(driver.clone());
        let inner = CxInner { driver: driver.clone(), facts: facts.clone(), _test: Some(test) };
        Self { inner: Arc::new(inner), own: false, ..Self::for_agent(&driver, &facts) }
    }
}

/// Unparks a tool call whose wait is dropped.
struct Unpark<'a, F: FnOnce(Ticket) -> Input> {
    driver: &'a Arc<Driver>,
    unpark: Option<F>,
    /// The scope of the call, if it must finish once it waits no longer.
    must_finish: Option<ScopeId>,
}

impl<F: FnOnce(Ticket) -> Input> Drop for Unpark<'_, F> {
    fn drop(&mut self) {
        if let Some(scope) = self.must_finish {
            // One that was stopped is about to be dropped too.
            let _ = self.driver.must_finish(scope);
        }
        if let Some(unpark) = self.unpark.take() {
            self.driver.ask_now(Asked::Park, Vec::new(), |op, _| unpark(op));
        }
    }
}

/// Sends an invoked call's [`ToolCallCompleted`] once: from its result, or as `cancelled` if the
/// call is dropped first.
struct InvokeCompletion {
    driver: Arc<Driver>,
    event: Option<ToolCallCompleted>,
}

impl InvokeCompletion {
    fn finish(&mut self, result: &Result<ToolValue, ToolError>) {
        let Some(mut event) = self.event.take() else { return };
        let answer = answer(result.clone());
        (event.content, event.is_error) = (answer.content, answer.is_error);
        if !matches!(result, Err(ToolError::Cancelled(_))) {
            event.error_kind = answer.error_kind;
        }
        self.driver.publish(event);
    }
}

impl Drop for InvokeCompletion {
    fn drop(&mut self) {
        if let Some(event) = self.event.take() {
            self.driver.publish(event);
        }
    }
}

impl std::fmt::Debug for Cx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cx")
            .field("agent_id", &self.agent_id())
            .field("lineage", self.lineage())
            .field("turn", &self.turn())
            .finish()
    }
}
