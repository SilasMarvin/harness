//! A policy written against core alone, and the wrapper that watches every policy.

use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::task::Poll;

use async_trait::async_trait;
use futures::FutureExt;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Error;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::ToolChoice;
use harness_core::ToolResult;
use harness_core::text_content;
use harness_core::without_bound_thinking;

use crate::act::Actor;
use crate::act::OnDrop;
use crate::act::Taken;
use crate::act::await_delivery;
use crate::act::took;
use crate::agent::answered;
use crate::agent::deep_message;
use crate::agent::offered;
use crate::agent::race;
use crate::agent::user;
use crate::plan::Act;
use crate::plan::Micros;
use crate::plan::Move;
use crate::plan::Operation;
use crate::plan::Reply;
use crate::rules;
use crate::world::Gone;
use crate::world::Live;
use crate::world::What;
use crate::world::World;

/// Notes what the session holds when the policy starts and when it returns.
pub struct Watched {
    pub world: Arc<World>,
    pub runtime: usize,
    pub inner: Arc<dyn Policy>,
    /// What dropping it does once it has run.
    pub dropped: Vec<Act>,
    pub held: Mutex<Option<OnDrop>>,
}

/// What `session` shows.
pub fn live(session: &Session) -> Live {
    let history = session.history().to_vec();
    let last = session.last_reply().map(|reply| {
        let ends = history.last().is_some_and(|m| Arc::ptr_eq(m, &reply.outcome.message));
        (reply.outcome.stop.clone(), reply.outcome.usage, ends)
    });
    Live {
        last,
        turn: session.cx().turn(),
        restored: session.restored_len(),
        interrupted: session.is_interrupted(),
        inbox_closed: session.is_inbox_closed(),
        history,
    }
}

#[async_trait]
impl Policy for Watched {
    fn name(&self) -> Cow<'static, str> {
        self.inner.name()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let (runtime, agent) = (self.runtime, session.cx().agent_id());
        let token = session.cx().cancel_token();
        self.world.with(|w| w.tokens.insert(agent, token));
        let run = self.world.saw(What::PolicyStarted { runtime, agent, state: live(session) });
        self.world.with(|w| w.runs.insert(agent, run));
        if !self.dropped.is_empty() {
            let cx = session.cx().clone();
            let actor = Actor::holding(self.world.clone(), runtime, cx);
            let held = OnDrop::new(actor, &self.dropped);
            *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some(held);
        }
        let run = AssertUnwindSafe(self.inner.run(session)).catch_unwind().await;
        let state = live(session);
        let cause = session.cx().cancel_cause();
        let (result, panic) = match run {
            Ok(result) => (result, None),
            Err(panic) => (Err(Error::AgentTaskFailed("sim: a panic".into())), Some(panic)),
        };
        let panicked = panic.is_some();
        let seen = result.clone();
        self.world.with(|w| w.tokens.remove(&agent));
        self.world.saw(What::PolicyEnded { runtime, agent, state, result: seen, cause, panicked });
        match panic {
            Some(panic) => std::panic::resume_unwind(panic),
            None => result,
        }
    }
}

/// What a run calls the push of a message that no history may hold.
pub const REFUSED_PUSH: &str = "refused push";

/// What a run calls `Session::try_recv`, which waits for nothing.
pub const TRY: &str = "try_recv";

/// How the text of a reply begins that no model call of the agent gave.
pub const ELSEWHERE: &str = "elsewhere ";
/// Starts the text of such a reply that the policy drew with `sample`.
pub const DRAWN: &str = "elsewhere drawn ";

/// Makes the moves of a plan.
pub struct Moves {
    pub world: Arc<World>,
    pub runtime: usize,
    pub moves: Vec<Move>,
    pub at_once: NonZeroUsize,
    /// See [`AgentPlan::reasons`](crate::plan::AgentPlan::reasons).
    pub reasons: bool,
}

/// Notes the end of a session call, or that it was dropped.
struct Calling<'a> {
    gone: &'a Gone<'a>,
    agent: AgentId,
    call: &'static str,
    op: u64,
    ended: bool,
}

impl Drop for Calling<'_> {
    fn drop(&mut self) {
        if !self.ended {
            let (agent, call, op) = (self.agent, self.call, self.op);
            self.gone.begins(What::SessionDropped { agent, call, op });
        }
    }
}

impl Moves {
    async fn call<T>(
        &self,
        agent: AgentId,
        call: &'static str,
        run: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.call_since(agent, call, run).await.0
    }

    /// What the session call `run` returned, and how much had been seen when the poll that returned
    /// it began.
    async fn call_since<T>(
        &self,
        agent: AgentId,
        call: &'static str,
        run: impl Future<Output = Result<T>>,
    ) -> (Result<T>, usize) {
        let op = self.world.number();
        self.world.saw(What::Session { agent, call, op });
        let gone = Gone::new(&self.world);
        let mut run = std::pin::pin!(run);
        let mut calling = Calling { gone: &gone, agent, call, op, ended: false };
        let (result, since) = std::future::poll_fn(|cx| {
            let since = self.world.so_far();
            run.as_mut().poll(cx).map(|result| (result, since))
        })
        .await;
        calling.ended = true;
        let error = result.as_ref().err().cloned();
        self.world.saw(What::SessionEnded { agent, call, op, error, since });
        (result, since)
    }

    /// A step, once the calls that an earlier one left open are dispatched.
    async fn step(&self, session: &mut Session) -> Result<()> {
        let agent = session.cx().agent_id();
        let request = self.request(session).await?;
        self.call(agent, "step", session.step(request, self.at_once)).await?;
        Ok(())
    }

    /// A request, once the tool uses that are still open are dispatched.
    async fn request(&self, session: &mut Session) -> Result<ModelRequest> {
        let agent = session.cx().agent_id();
        match self.call(agent, "build_request", session.build_request()).await {
            Err(Error::UnansweredToolUses(_)) => {
                self.call(agent, "dispatch", session.dispatch(self.at_once)).await?;
                self.call(agent, "build_request", session.build_request()).await
            }
            request => request,
        }
    }

    async fn push(&self, session: &mut Session, message: Message) -> Result<()> {
        let agent = session.cx().agent_id();
        self.call(agent, "push", session.push(message)).await
    }

    /// Push `message`, which no history may hold.
    async fn push_refused(&self, session: &mut Session, message: Message) {
        let agent = session.cx().agent_id();
        let _ = self.call(agent, REFUSED_PUSH, session.push(message)).await;
    }

    /// The next delivery, if one comes in time.
    async fn delivery(&self, session: &mut Session, patience: Micros) -> Result<Option<Taken>> {
        let agent = session.cx().agent_id();
        let received = self.call_since(agent, "recv", session.recv());
        let received = race(received, self.world.sim().wait(patience)).await;
        let Some((delivery, since)) = received else { return Ok(None) };
        let delivery = delivery?;
        took(&self.world, agent, &delivery, Some(since));
        Ok(Some(Taken::new(self.world.clone(), delivery)))
    }

    async fn receive(&self, session: &mut Session, patience: Micros) -> Result<()> {
        let Some(mut delivery) = self.delivery(session, patience).await? else { return Ok(()) };
        let token = delivery.get().text();
        if delivery.get().is_request() && !crate::rng::hash_str(&token).is_multiple_of(3) {
            let (cx, answer) = (session.cx(), text_content(format!("re {token}")));
            // Refused, and the request stays to be answered.
            let refused = cx.reply(delivery.get(), deep_message().content);
            let (agent, error) = (cx.agent_id(), refused.err());
            self.world.saw(What::TookTooDeep { agent, content: true, error });
            let ok = delivery.answer(|delivery| cx.reply(delivery, answer));
            self.world.saw(What::Replied { token: token.clone(), ok });
        }
        self.push(session, user(token)).await
    }

    /// `reply` as that of a call made elsewhere.
    fn elsewhere(&self, reply: &Reply) -> Outcome {
        let number = self.world.number();
        let (mut content, stop, usage) = answered(reply, number, |i| format!("e{number}.{i}"));
        content[0] = Block::text(format!("{ELSEWHERE}{number}"));
        Outcome::new(Arc::new(Message::new(Role::Assistant, content)), stop, usage)
    }

    /// Draw a reply to `request` and append it with a text of the policy's own, which still ends in
    /// the call's number, and without the reasoning, which is bound to the text it had.
    async fn append_sample(&self, session: &mut Session, request: ModelRequest) -> Result<()> {
        let agent = session.cx().agent_id();
        let mut drawn = self.call(agent, "sample", session.sample(request)).await?;
        let mut message = Message::clone(&without_bound_thinking(&[drawn.message])[0]);
        let number = drawn.usage.input_tokens;
        if let Some(text) = message.content.iter_mut().find(|block| block.as_text().is_some()) {
            *text = Block::text(format!("{DRAWN}{number}"));
        }
        drawn.message = Arc::new(message);
        self.call(agent, "append_reply", session.append_reply(drawn)).await
    }

    /// Append `reply` as that of a call made elsewhere, then dispatch its tool uses.
    async fn append_reply(&self, session: &mut Session, reply: &Reply) -> Result<()> {
        let agent = session.cx().agent_id();
        let outcome = self.elsewhere(reply);
        self.call(agent, "append_reply", session.append_reply(outcome)).await?;
        self.call(agent, "dispatch", session.dispatch(self.at_once)).await
    }

    async fn make(&self, session: &mut Session, made: &Move) -> Result<()> {
        let (world, agent) = (&self.world, session.cx().agent_id());
        match made {
            Move::Step => self.step(session).await?,
            Move::StepOnly(tool) => {
                let mut request = self.request(session).await?;
                // Its reasoning is bound to the tools listed, and not to the choice among them.
                if self.reasons {
                    let has = request.tools.iter().any(|spec| spec.name == tool.name());
                    request.params.tool_choice = match has {
                        true => ToolChoice::Named(tool.name().into()),
                        false => ToolChoice::None,
                    };
                } else {
                    request.tools.retain(|spec| spec.name == tool.name());
                }
                world.saw(What::Offering { agent, tools: offered(&request) });
                self.call(agent, "step", session.step(request, self.at_once)).await?;
            }
            Move::StepFor(patience) => {
                let patience = world.sim().wait(*patience);
                if let Some(stepped) = race(self.step(session), patience).await {
                    stepped?;
                }
            }
            Move::CallThenDispatch(wait) => {
                let request = self.call(agent, "build_request", session.build_request()).await?;
                self.call(agent, "call", session.call(request)).await?;
                let cancelled = session.cx().cancel_token();
                if race(cancelled.cancelled(), world.wait(*wait)).await.is_some() {
                    return Err(Error::Cancelled);
                }
                self.call(agent, "dispatch", session.dispatch(self.at_once)).await?;
            }
            Move::CallSampleDispatch => {
                let request = self.call(agent, "build_request", session.build_request()).await?;
                self.call(agent, "call", session.call(request.clone())).await?;
                match self.call(agent, "sample", session.sample(request)).await {
                    Ok(_) | Err(Error::Interrupted) => {}
                    Err(error) => return Err(error),
                }
                self.call(agent, "dispatch", session.dispatch(self.at_once)).await?;
            }
            Move::Sample(n) => {
                let request = self.call(agent, "build_request", session.build_request()).await?;
                let draw = |_| self.call(agent, "sample", session.sample(request.clone()));
                for drawn in futures::future::join_all((0..*n).map(draw)).await {
                    drawn?;
                }
            }
            Move::SampleThenAppend => {
                let request = self.request(session).await?;
                self.append_sample(session, request).await?;
                self.call(agent, "dispatch", session.dispatch(self.at_once)).await?;
            }
            Move::StepAndWatch(wait) => {
                let request = self.call(agent, "build_request", session.build_request()).await?;
                let cx = session.cx().clone();
                let watch =
                    race(await_delivery(world, &cx, world.run_of(agent), true), world.wait(*wait));
                let step = self.call(agent, "step", session.step(request, self.at_once));
                futures::join!(step, watch).0?;
            }
            Move::Beside { op, give_up, each, first, stays } => {
                let request = match op {
                    Operation::Step
                    | Operation::Call
                    | Operation::Sample
                    | Operation::SampleThenAppend => Some(self.request(session).await?),
                    _ => None,
                };
                let actor = Actor::holding(world.clone(), self.runtime, session.cx().clone());
                let beside = futures::future::join_all(each.iter().map(|acts| actor.all(acts)));
                let mut beside = std::pin::pin!(beside);
                let operation = world.until(*give_up, self.operate(session, op, request));
                let mut operation = std::pin::pin!(operation);
                let (mut ended, mut over) = (None, false);
                let made = std::future::poll_fn(|cx| {
                    over = over || *first && beside.as_mut().poll(cx).is_ready();
                    if ended.is_none()
                        && let Poll::Ready(made) = operation.as_mut().poll(cx)
                    {
                        ended = Some(made);
                    }
                    let last = !first && (*stays || ended.is_none());
                    over = over || last && beside.as_mut().poll(cx).is_ready();
                    match over || !stays {
                        true => ended.take().map_or(Poll::Pending, Poll::Ready),
                        false => Poll::Pending,
                    }
                });
                made.await.transpose()?;
            }
            Move::Receive(patience) => self.receive(session, *patience).await?,
            Move::Discard(patience) => {
                if let Some(delivery) = self.delivery(session, *patience).await? {
                    let token = delivery.get().text();
                    session.discard(delivery.give());
                    world.saw(What::Discarded { agent, token });
                }
            }
            Move::HandOff { wait, after } => {
                let Some(mut delivery) = self.delivery(session, *wait).await? else {
                    return Ok(());
                };
                let (world, cx, after) = (world.clone(), session.cx().clone(), *after);
                world.clone().sim().spawn_task(async move {
                    world.wait(after).await;
                    let token = delivery.get().text();
                    if delivery.get().is_request() {
                        let answer = text_content(format!("re {token}"));
                        let ok = delivery.answer(|delivery| cx.reply(delivery, answer));
                        world.saw(What::Replied { token, ok });
                    }
                });
            }
            Move::PushUser => {
                let text = format!("prompt {}", world.number());
                self.push(session, user(text)).await?;
            }
            Move::PushTooDeep => self.push_refused(session, deep_message()).await,
            Move::TryReceive(most) => {
                for _ in 0..*most {
                    let op = world.number();
                    world.saw(What::Session { agent, call: TRY, op });
                    let since = world.so_far();
                    let tried = session.try_recv();
                    let error = tried.as_ref().err().cloned();
                    world.saw(What::Tried { agent, took: matches!(tried, Ok(Some(_))) });
                    world.saw(What::SessionEnded { agent, call: TRY, op, error, since });
                    let Some(delivery) = tried? else { break };
                    took(world, agent, &delivery, Some(since));
                    let delivery = Taken::new(world.clone(), delivery);
                    self.push(session, user(delivery.get().text())).await?;
                }
            }
            Move::AppendReply(reply) => self.append_reply(session, reply).await?,
            Move::PushOrphanResult => {
                let content = text_content("orphan");
                let result =
                    ToolResult { id: "orphan".into(), content, is_error: false, error_kind: None };
                self.push_refused(session, Message::tool_results(vec![result])).await;
            }
            Move::PushEmptyResults => {
                self.push_refused(session, Message::new(Role::Tool, Vec::new())).await;
            }
            Move::WaitThroughCx(patience) => {
                let cx = session.cx().clone();
                let waited = await_delivery(world, &cx, world.run_of(agent), true);
                if let Some(waited) = race(waited, world.sim().wait(*patience)).await {
                    waited?;
                }
            }
            Move::Compact => self.compact(session).await?,
            Move::CompactAndWatch(wait) => {
                let cx = session.cx().clone();
                let watch =
                    race(await_delivery(world, &cx, world.run_of(agent), true), world.wait(*wait));
                futures::join!(self.compact(session), watch).0?;
            }
            Move::IgnoreInterrupts | Move::IgnoreErrors => {}
            Move::Do(act) => {
                let actor = Actor::holding(world.clone(), self.runtime, session.cx().clone());
                let _ = actor.act(act).await;
            }
            Move::Panic => panic!("sim: the policy panicked"),
        }
        Ok(())
    }

    /// Runs `op` with `request`, which it is given if it takes one.
    async fn operate(
        &self,
        session: &mut Session,
        op: &Operation,
        request: Option<ModelRequest>,
    ) -> Result<()> {
        let agent = session.cx().agent_id();
        match (op, request) {
            (Operation::Step, Some(request)) => {
                self.call(agent, "step", session.step(request, self.at_once)).await.map(drop)
            }
            (Operation::Call, Some(request)) => {
                self.call(agent, "call", session.call(request)).await.map(drop)
            }
            (Operation::Sample, Some(request)) => {
                self.call(agent, "sample", session.sample(request)).await.map(drop)
            }
            (Operation::SampleThenAppend, Some(request)) => {
                self.append_sample(session, request).await
            }
            (Operation::Dispatch, _) => {
                self.call(agent, "dispatch", session.dispatch(self.at_once)).await
            }
            (Operation::AppendReply(reply), _) => {
                let outcome = self.elsewhere(reply);
                self.call(agent, "append_reply", session.append_reply(outcome)).await
            }
            (Operation::Push, _) => {
                let text = format!("prompt {}", self.world.number());
                self.push(session, user(text)).await
            }
            (Operation::Checkpoint, _) => self.compact(session).await,
            _ => self.call(agent, "build_request", session.build_request()).await.map(drop),
        }
    }

    /// Checkpoint the latest part of the history. If that is refused, as the session did not show
    /// all of it, do so with what it then shows.
    async fn compact(&self, session: &mut Session) -> Result<()> {
        let agent = session.cx().agent_id();
        let Some(kept) = rules::compact(session.history()) else { return Ok(()) };
        let made = self.call(agent, "checkpoint", session.checkpoint_context(kept)).await;
        if !matches!(made, Err(Error::StaleCheckpoint)) {
            return made;
        }
        let Some(kept) = rules::compact(session.history()) else { return Ok(()) };
        self.call(agent, "checkpoint", session.checkpoint_context(kept)).await
    }
}

#[async_trait]
impl Policy for Moves {
    fn name(&self) -> Cow<'static, str> {
        "Moves".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let all = self.moves.contains(&Move::IgnoreErrors);
        let interrupts = self.moves.contains(&Move::IgnoreInterrupts);
        let ignores = |error: &Error| all || interrupts && matches!(error, Error::Interrupted);
        if !session.unanswered_tool_uses().is_empty() {
            let agent = session.cx().agent_id();
            match self.call(agent, "dispatch", session.dispatch(self.at_once)).await {
                Err(error) if ignores(&error) => {}
                dispatched => dispatched?,
            }
        }
        for made in &self.moves {
            match self.make(session, made).await {
                Err(error) if ignores(&error) => {}
                made => made?,
            }
        }
        let last = session.history().iter().rfind(|m| m.role == Role::Assistant).cloned();
        Ok(last.unwrap_or_else(|| Arc::new(Message::assistant("done"))))
    }
}
