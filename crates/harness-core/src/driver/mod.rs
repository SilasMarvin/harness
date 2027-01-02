//! One agent: its kernel state in one mutex, and what core holds for it.
//!
//! The kernel decides the agent's history rules, the order of everything it does, what stopped it
//! and what becomes of an interrupt. A [`Driver`] tells it what happens and carries out the effects
//! it answers with, before the lock is released. Nothing done under the lock waits, takes the lock
//! of another agent, or runs code that is not core's, which may call back into the agent: a waker,
//! the drop of a user's value, the message of a user's error. [`After`] holds what must wait until
//! it is free.

mod batch;
mod pump;
mod scopes;
mod told;
mod waiting;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::task::Waker;

use harness_kernel::CallId;
use harness_kernel::Cause;
use harness_kernel::Effect;
use harness_kernel::Entry;
use harness_kernel::Input;
use harness_kernel::Invalid;
use harness_kernel::Item;
use harness_kernel::Outcome as Done;
use harness_kernel::Phase;
use harness_kernel::Receive;
use harness_kernel::Request;
use harness_kernel::Rule;
use harness_kernel::Source;
use harness_kernel::State;
use harness_kernel::Ticket;
use harness_kernel::Written;
use parking_lot::Mutex;
use parking_lot::MutexGuard;
use uuid::Uuid;

pub(crate) use self::batch::Body;
use self::batch::Change;
pub(crate) use self::batch::with_instructions;
pub(crate) use self::pump::answer;
pub(crate) use self::pump::checked_value;
pub(crate) use self::pump::start_pump;
pub(crate) use self::scopes::CallScope;
pub(crate) use self::scopes::Held;
pub(crate) use self::scopes::ROOT;
pub(crate) use self::scopes::ScopeId;
use self::scopes::Scopes;
pub(crate) use self::scopes::Under;
use self::told::Told;
pub(crate) use self::waiting::Asked;
use self::waiting::Waiter;
pub(crate) use self::waiting::Waiting;
use crate::after::After;
use crate::attempt::Replied;
use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::content::text_content;
use crate::depth::checked_content;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::error::Result;
use crate::error::ToolErrorKind;
use crate::event::AgentSpawned;
use crate::event::DeliveryDropped;
use crate::event::DropReason;
use crate::event::ModelAttemptDiscarded;
use crate::event::ModelCallFailed;
use crate::foreign;
use crate::foreign::Guarded;
use crate::foreign::Shared;
use crate::harness::LiveAgent;
use crate::harness::LiveReservation;
use crate::harness::Running;
use crate::harness::RuntimeShared;
use crate::id::AgentId;
use crate::interrupt::Answer as InterruptAnswer;
use crate::interrupt::Interrupt;
use crate::interrupt::Interrupting;
use crate::lineage::Lineage;
use crate::mailbox::Delivery;
use crate::mailbox::DeliveryId;
use crate::middleware::Next;
use crate::middleware::ToolCall;
use crate::policy::Policy;
use crate::provider::UsageMeter;
use crate::session::HistorySnapshot;
use crate::session::LastReply;
use crate::session::Session;
use crate::session::unanswered;
use crate::shape::Ids;
use crate::spawn::Lifetime;
use crate::subscription::Event;
use crate::tool::ToolSet;
use crate::watched::Signal;
use crate::watched::Stop;
use crate::watched::Watched;

/// One agent, from the reservation of its inbox to its finish.
pub(crate) struct Driver {
    pub(crate) id: AgentId,
    /// Names its inbox in a [`DeliveryId`].
    inbox: Uuid,
    pub(crate) rt: Arc<RuntimeShared>,
    /// Fires once the agent is stopped, or its policy has returned.
    pub(crate) stopped: Arc<Stop>,
    /// Fires once nothing more happens to the agent, or its reservation is dropped.
    pub(crate) over: Signal,
    /// The agent's result, once it has finished.
    finished: Watched<Option<Guarded<Result<Arc<Message>>>>>,
    told: Arc<Told>,
    inner: Mutex<Inner>,
}

/// What a spawn fixes about an agent for its run.
pub(crate) struct Facts {
    pub(crate) name: Option<String>,
    pub(crate) lineage: Lineage,
    pub(crate) lifetime: Lifetime,
    /// See [`Agent::keep_parked_calls`](crate::Agent::keep_parked_calls).
    pub(crate) keep_parked: bool,
    /// What this run's model calls have used.
    pub(crate) usage: Arc<UsageMeter>,
    pub(crate) tools: Arc<ToolSet>,
    /// The agent's tool chain, which its tool calls and
    /// [`invoke_tool`](crate::Cx::invoke_tool) run.
    pub(crate) tool_chain: Next<ToolCall>,
    /// The number of the agent's latest model call.
    pub(crate) calls: AtomicU64,
}

/// What a start needs once the agent is journaled.
pub(crate) struct Start {
    pub(crate) policy: Shared<dyn Policy>,
    pub(crate) session: Guarded<Session>,
    /// How many messages of the history the start brings.
    pub(crate) brought: usize,
}

/// All a start gives the agent.
pub(crate) struct Launch {
    pub(crate) facts: Arc<Facts>,
    pub(crate) start: Start,
    pub(crate) spawned: AgentSpawned,
    /// The messages the start appends.
    pub(crate) seed: Vec<Arc<Message>>,
    pub(crate) resumed: Option<Resumed>,
    pub(crate) live: LiveReservation,
    pub(crate) running: Running,
}

/// What a resumed agent's journal holds.
pub(crate) struct Resumed {
    pub(crate) ids: Ids,
    pub(crate) entries: Vec<harness_kernel::Entry>,
    pub(crate) history: Vec<Arc<Message>>,
    pub(crate) last_reply: Option<LastReply>,
    /// Instructions to put at the head of the history, with a checkpoint in the resume's write.
    pub(crate) instructions: Option<Arc<Message>>,
}

/// The agent's history as its journal has it.
#[derive(Clone, Default)]
pub(crate) struct Live {
    /// The writes made when it was read.
    pub(crate) version: u64,
    pub(crate) history: Arc<Vec<Arc<Message>>>,
    pub(crate) last_reply: Option<LastReply>,
    /// See [`Session::is_interrupted`].
    pub(crate) interrupted: bool,
    /// Instructions a resume brought that the history does not have yet.
    pub(crate) instructions: Option<Arc<Message>>,
}

impl Live {
    /// Whether a session showing this shows `other` too.
    pub(crate) fn shows(&self, other: &Self) -> bool {
        let reply = |live: &Self| {
            let reply = live.last_reply.as_ref();
            reply.map(|reply| (Arc::as_ptr(&reply.outcome.message), reply.measures_context))
        };
        Arc::ptr_eq(&self.history, &other.history)
            && self.interrupted == other.interrupted
            && reply(self) == reply(other)
    }
}

/// An error and its message, made before the agent's lock was taken: the error may be of a user's
/// own type.
#[derive(Clone)]
struct Failure {
    error: Guarded<Error>,
    text: String,
    kind: ErrorKind,
}

impl Failure {
    fn new(error: Error) -> Self {
        Self { text: foreign::text(&error), kind: error.kind(), error: Guarded::new(error) }
    }

    /// The same for an error that core made, which may be under the lock.
    fn of_core(error: Error) -> Self {
        Self::new(error)
    }
}

/// What the pump has to do.
enum Work {
    Write(batch::Batch),
    Policy(Box<Start>),
    Call { dispatch: Ticket, call: CallId },
    Recover(CallId),
}

/// The task that writes the agent's events and starts its tasks.
enum Pump {
    /// None runs. Work waits for one.
    Idle,
    Running(Option<Waker>),
    /// It ended before the agent did, as when its executor stopped. No write can be made.
    Lost,
}

/// A tool call that answers the model.
struct CallRun {
    scope: ScopeId,
    /// It was told to stop.
    cut: bool,
    /// Its task was dropped.
    lost: bool,
}

/// A model call.
struct ModelCallRun {
    /// Its number.
    call: u64,
    turn: Option<u32>,
    /// Its attempts that replied.
    replied: Vec<Replied>,
}

/// What a tool call returned: its content, and whether it is an error.
#[derive(Clone)]
pub(crate) struct Answer {
    pub(crate) content: Content,
    pub(crate) is_error: bool,
    pub(crate) error_kind: Option<ToolErrorKind>,
}

impl Answer {
    fn error(text: impl Into<String>, error_kind: Option<ToolErrorKind>) -> Self {
        Self { content: text_content(text), is_error: true, error_kind }
    }
}

struct Inner {
    me: Weak<Driver>,
    id: AgentId,
    rt: Arc<RuntimeShared>,
    state: State,
    ticket: Ticket,
    /// Inputs that carrying out an effect gave rise to.
    owed: VecDeque<Input>,
    waiting: HashMap<Ticket, Waiter>,
    /// For each interrupt the kernel has not answered, those who wait for its report, and what
    /// each is told once that is durable.
    interrupts: HashMap<Ticket, Vec<(Interrupt, Arc<InterruptAnswer>)>>,
    /// Those whose interrupt nothing will report as the agent is ending, which its end answers.
    interrupted_late: Vec<Arc<InterruptAnswer>>,
    ids: Ids,

    /// What a request brought, until the kernel asks for it to be written.
    given: HashMap<Ticket, VecDeque<Body>>,
    /// The text a model call had streamed when it ended, if it is worth keeping.
    cut: HashMap<Ticket, String>,
    /// The error a middleware chain ended with.
    failed: HashMap<Ticket, Failure>,
    /// What calls returned, until it is written, each with the newest request there was by then.
    returned: HashMap<(Ticket, CallId), (Answer, Ticket)>,
    recovered: HashMap<CallId, Answer>,
    /// Requests that failed, though what they brought may still be written, each with the newest
    /// request there was by then and its error.
    abandoned: Vec<(Ticket, Ticket, Failure)>,
    /// A write is in progress. While none is, none waits to be made.
    writing: bool,
    /// Each model call that has not completed or failed.
    model_calls: HashMap<Ticket, ModelCallRun>,

    scopes: Scopes,
    chains: HashMap<Ticket, ScopeId>,
    calls: HashMap<(Ticket, CallId), CallRun>,
    /// The latest dispatch, and the tools its calls may run.
    dispatched: Option<(Ticket, Arc<ToolSet>)>,
    /// The sub-agents are to finish.
    closing: bool,

    arriving: Option<Delivery>,
    inbox_id: Uuid,
    inbox: VecDeque<Delivery>,
    /// Those it ended without taking. Dropping one fails the request it carries, so they are kept
    /// until the agent is over: its requester may then resume it.
    untaken: Vec<Delivery>,

    live: Live,
    /// What the write in progress changes, once it is durable.
    changes: Vec<Change>,

    /// Set when the agent starts.
    facts: Option<Arc<Facts>>,
    told: Arc<Told>,
    /// An agent is being launched here, or has been.
    claimed: bool,
    start: Option<Box<Start>>,
    start_op: Ticket,
    /// The start's write has been asked for.
    start_written: bool,
    /// The start was dropped before that, or its write failed.
    given_up: bool,
    spawned: Option<AgentSpawned>,
    recovery: Arc<Stop>,
    /// Its `AgentSpawned` is journaled, and it is not over.
    listed: bool,
    /// An agent that [`Cx::for_test`](crate::Cx::for_test) made. Its spawn is not journaled, and
    /// it does not finish.
    test: bool,
    /// The last [`Cx`](crate::Cx) of such an agent is gone. It is over once its writes are made.
    left: bool,
    held: Option<Held>,
    reserved: Option<LiveReservation>,
    running: Option<Running>,

    work: VecDeque<Work>,
    pump: Pump,

    /// The policy's result, and then the agent's.
    result: Option<Result<Arc<Message>, Failure>>,
    /// The write in progress is the agent's last.
    finishing: bool,
    /// The error of the first write that failed.
    failure: Option<Failure>,
    /// A sub-agent that one of its calls waits for was lost to its journal with this. The next
    /// write is not made, and counts as one that failed with it. If that is the finish it is made,
    /// and says so.
    lost: Option<Failure>,
    /// Nothing more happens to it.
    over: bool,
    /// Those who wait for its end have been told.
    ended: bool,
    /// Nothing more of it is published: its finish was, or it ended without one.
    silent: bool,
}

impl Driver {
    /// An agent that has not started. Its inbox takes deliveries.
    pub(crate) fn new(rt: Arc<RuntimeShared>, id: AgentId) -> Arc<Self> {
        let stopped = Arc::<Stop>::default();
        let told = Arc::<Told>::default();
        let inbox_id = Uuid::now_v7();
        Arc::new_cyclic(|me| {
            let inner = Inner {
                me: me.clone(),
                id,
                rt: rt.clone(),
                state: State::new(false),
                ticket: 0,
                owed: VecDeque::new(),
                waiting: HashMap::new(),
                interrupts: HashMap::new(),
                interrupted_late: Vec::new(),
                ids: Ids::default(),
                given: HashMap::new(),
                cut: HashMap::new(),
                failed: HashMap::new(),
                returned: HashMap::new(),
                recovered: HashMap::new(),
                abandoned: Vec::new(),
                writing: false,
                model_calls: HashMap::new(),
                scopes: Scopes::new(stopped.clone()),
                chains: HashMap::new(),
                calls: HashMap::new(),
                dispatched: None,
                closing: false,
                arriving: None,
                inbox_id,
                inbox: VecDeque::new(),
                untaken: Vec::new(),
                live: Live::default(),
                changes: Vec::new(),
                facts: None,
                told: told.clone(),
                claimed: false,
                start: None,
                start_op: 0,
                start_written: false,
                given_up: false,
                spawned: None,
                recovery: Arc::default(),
                listed: false,
                test: false,
                left: false,
                held: None,
                reserved: None,
                running: None,
                work: VecDeque::new(),
                pump: Pump::Idle,
                result: None,
                finishing: false,
                failure: None,
                lost: None,
                over: false,
                ended: false,
                silent: false,
            };
            Self {
                id,
                inbox: inbox_id,
                rt,
                stopped,
                over: Signal::default(),
                finished: Watched::new(None),
                told,
                inner: Mutex::new(inner),
            }
        })
    }

    /// Change the agent under its lock, then do what that leaves to do.
    fn with<T>(&self, change: impl FnOnce(&mut Inner, &mut After) -> T) -> T {
        let mut after = After::default();
        let mut inner = self.inner.lock();
        let result = change(&mut inner, &mut after);
        // Nothing waits to be written.
        if !inner.writing {
            inner.forget_before(Ticket::MAX, &mut after);
            inner.settle(&mut after);
        }
        drop(inner);
        after.run();
        result
    }

    fn input(&self, input: Input) {
        self.with(|inner, after| inner.input(input, after));
    }

    /// Make a request of the kernel, which brings `bodies`.
    pub(crate) fn ask(
        self: &Arc<Self>,
        asked: Asked,
        bodies: Vec<Body>,
        input: impl FnOnce(Ticket, &mut Ids) -> Input,
    ) -> Waiting {
        let op = self.with(|inner, after| inner.ask(asked, bodies, input, after));
        Waiting::new(self.clone(), op)
    }

    /// The same, for a request that may be answered at once. A later answer reaches nobody.
    pub(crate) fn ask_now(
        &self,
        asked: Asked,
        bodies: Vec<Body>,
        input: impl FnOnce(Ticket, &mut Ids) -> Input,
    ) -> Option<Result<Done>> {
        self.with(|inner, after| {
            let op = inner.ask(asked, bodies, input, after);
            inner.waiting.remove(&op).and_then(|waiter| waiter.reply)
        })
    }

    /// Replace the history `seen` with `replacement`. Fails with [`Error::StaleCheckpoint`] if the
    /// agent's is another once what changes it now has ended.
    pub(crate) async fn checkpoint(
        self: &Arc<Self>,
        seen: &Arc<Vec<Arc<Message>>>,
        replacement: Vec<Arc<Message>>,
    ) -> Result<()> {
        let empty = |op, _: &mut Ids| Input::Begin { op, request: Request::Push(Vec::new()) };
        loop {
            let (settled, op) = self.with(|inner, after| {
                // The kernel answers this at once if nothing is changing the history. The
                // checkpoint that follows it under the lock then changes the history next.
                let op = inner.ask(Asked::Push, Vec::new(), empty, after);
                let waiter = inner.waiting.get_mut(&op).expect("it was just asked");
                let Some(reply) = waiter.reply.take() else { return Ok((false, op)) };
                inner.waiting.remove(&op);
                reply?;
                if !Arc::ptr_eq(seen, &inner.live.history) {
                    return Err(Error::StaleCheckpoint);
                }
                let shapes = replacement.clone();
                let bodies =
                    vec![Body::Context { messages: replacement.clone(), instructed: false }];
                let checkpoint = |op, ids: &mut Ids| {
                    let request = Request::Checkpoint(ids.shapes(&shapes));
                    Input::Begin { op, request }
                };
                Ok((true, inner.ask(Asked::Checkpoint, bodies, checkpoint, after)))
            })?;
            Waiting::new(self.clone(), op).await?;
            if settled {
                return Ok(());
            }
        }
    }

    /// Run as an agent that [`Cx::for_test`](crate::Cx::for_test) made.
    pub(crate) fn run_as_test(self: &Arc<Self>, facts: Arc<Facts>) {
        self.with(|inner, after| {
            inner.test = true;
            inner.listed = true;
            inner.facts = Some(facts);
            inner.ask(Asked::Start, Vec::new(), |op, _| Input::Spawn { op, seed: vec![] }, after);
            inner.waiting.clear();
        });
    }

    pub(crate) fn stop(&self, cause: Cause) {
        self.input(Input::Stop(cause));
    }

    /// Cancel the agent and all below it. They have been told when this returns, and their tokens
    /// are cancelled, whoever else is stopping them, but for one that ends before this gets to it.
    pub(crate) fn cancel(self: &Arc<Self>) {
        self.with(|inner, after| {
            inner.input(Input::Stop(Cause::Cancelled), after);
            inner.scopes.force(after);
        });
        // Someone who stopped one of them before may still be passing that on, and it is not told
        // again. So pass on every stop there is, taking one agent's lock at a time.
        let mut below = vec![self.clone()];
        while let Some(agent) = below.pop() {
            agent.with(|inner, after| {
                inner.hear(after);
                inner.scopes.pass_on(&mut below, after);
            });
            foreign::discard(agent);
        }
    }

    /// Stop the agent if something above it was stopped.
    pub(crate) fn hear(&self, after: &mut After) {
        self.inner.lock().hear(after);
    }

    /// Interrupt the agent's work, or the work that serves `delivery`.
    pub(crate) fn interrupt(
        &self,
        delivery: Option<DeliveryId>,
        note: Option<Content>,
    ) -> Interrupting {
        let note = match note.filter(|note| !note.is_empty()) {
            Some(note) => match checked_content(note, "the interrupt's note") {
                Ok(note) => Some(Arc::new(Message::new(Role::User, note))),
                Err(error) => return Interrupting::refused(error),
            },
            None => None,
        };
        let delivery = delivery.map(|delivery| delivery.number_in(self.inbox));
        Interrupting::new(self.with(|inner, after| inner.interrupt(delivery, note, after)))
    }

    /// Queue `delivery`. Fails with [`Error::Closed`] once the inbox is closed.
    pub(crate) fn deliver(&self, delivery: Delivery) -> Result<DeliveryId> {
        self.with(|inner, after| {
            inner.arriving = Some(delivery);
            inner.input(Input::Deliver, after);
            match inner.arriving.take() {
                None => Ok(inner.inbox.back().expect("it was just queued").id()),
                Some(refused) => {
                    after.release(refused);
                    Err(Error::Closed)
                }
            }
        })
    }

    pub(crate) fn close_inbox(&self) {
        self.input(Input::CloseInbox);
    }

    pub(crate) fn is_inbox_closed(&self) -> bool {
        self.inner.lock().state.is_inbox_closed()
    }

    /// The next delivery queued.
    pub(crate) fn take_delivery(&self) -> Result<Option<Delivery>> {
        self.with(|inner, after| {
            let take = |op, _: &mut Ids| Input::Receive { op, how: Receive::Take };
            let op = inner.ask(Asked::Receive, Vec::new(), take, after);
            let reply = inner.waiting.remove(&op).and_then(|waiter| waiter.reply);
            match reply.expect("the kernel answers a take at once")? {
                Done::Took(_) => Ok(inner.inbox.pop_front()),
                _ => Ok(None),
            }
        })
    }

    /// What stopped the agent, if anything did.
    pub(crate) fn stop_cause(&self) -> Option<Cause> {
        self.with(|inner, after| {
            inner.hear(after);
            inner.state.stop()
        })
    }

    /// A sub-agent that one of the agent's calls waits for was lost to its journal with `error`, or
    /// could not be read from it. The agent fails as if its own next write had, so what the call
    /// makes of that is not journaled. Fails with what stopped the agent, if anything did: that
    /// ends the call already.
    pub(crate) fn lose_sub_agent(&self, error: Error) -> Result<(), Cause> {
        self.with(|inner, after| {
            inner.hear(after);
            inner.state.stop().map_or(Ok(()), Err)?;
            inner.lost.get_or_insert(Failure::of_core(error));
            Ok(())
        })
    }

    pub(crate) fn turn(&self) -> u32 {
        self.inner.lock().state.history().turns()
    }

    pub(crate) fn live(&self) -> Live {
        let inner = self.inner.lock();
        Live { interrupted: inner.state.history().is_interrupted(), ..inner.live.clone() }
    }

    /// A context update that began with [`Live::instructions`] has ended without an error, also if
    /// it changed nothing.
    pub(crate) fn instructed(&self) {
        self.inner.lock().live.instructions = None;
    }

    pub(crate) fn snapshot(&self) -> HistorySnapshot {
        let inner = self.inner.lock();
        let turn = inner.state.history().turns();
        HistorySnapshot { history: (*inner.live.history).clone(), turn }
    }

    /// The agent, if it is running.
    pub(crate) fn listed(&self) -> Option<LiveAgent> {
        let inner = self.inner.lock();
        let facts = inner.facts.as_ref().filter(|_| inner.listed)?;
        Some(LiveAgent {
            id: self.id,
            name: facts.name.clone(),
            lineage: facts.lineage.clone(),
            lifetime: facts.lifetime,
            waiting_for_input: inner.state.is_waiting(),
        })
    }

    /// Whether an agent has been started here.
    pub(crate) fn is_started(&self) -> bool {
        self.inner.lock().state.phase() != Phase::New
    }

    /// The agent's result, once it has finished.
    pub(crate) async fn finished(&self) -> Result<Arc<Message>> {
        self.finished.until(|result| result.as_deref().cloned()).await
    }

    /// The operation's middleware chain ended with what it brings, or with an error. `text`: what
    /// to keep of a model call if an interrupt cut it off.
    pub(crate) fn chain_ended(
        &self,
        op: Ticket,
        text: Option<String>,
        ended: Result<Vec<Body>>,
        input: impl FnOnce(&mut Ids) -> Input,
    ) {
        let ended = ended.map_err(Failure::new);
        self.with(|inner, after| {
            // First and once, since hearing of it forgets what no write is to use.
            inner.hear(after);
            match ended {
                Ok(bodies) => _ = inner.given.insert(op, bodies.into()),
                Err(error) => _ = inner.failed.insert(op, error),
            }
            inner.cut.extend(text.map(|text| (op, text)));
            let input = input(&mut inner.ids);
            inner.step(input, after);
        });
    }

    /// A model call starts: what [`ModelCallFailed`] will say of it if it does not complete.
    pub(crate) fn model_call_started(&self, op: Ticket, call: u64, turn: Option<u32>) {
        self.with(|inner, after| {
            inner.model_calls.insert(op, ModelCallRun { call, turn, replied: Vec::new() });
            let started = crate::event::ModelCallStarted { agent: inner.id, call, turn };
            inner.emit(started, after);
        });
    }

    /// An attempt of a model call replied. Unless the call completes with that, it is discarded
    /// once the call ends, or now if it has.
    pub(crate) fn attempt_replied(self: &Arc<Self>, replied: Replied) {
        let late = self.with(|inner, _| {
            let mut runs = inner.model_calls.values_mut();
            match runs.find(|run| run.call == replied.attempt.call) {
                Some(run) => {
                    run.replied.push(replied);
                    None
                }
                None => Some(replied),
            }
        });
        if let Some(replied) = late {
            self.attempt_discarded(replied.discarded());
        }
    }

    /// Send subscribers `event`, which is of this agent. False, sending nothing, once it is
    /// silent.
    pub(crate) fn publish(&self, event: impl Into<Event>) -> bool {
        self.with(|inner, after| {
            inner.emit(event, after);
            !inner.silent
        })
    }

    /// Start something in `scope`, which publishes the event that `start` returns. Fails, starting
    /// nothing, if the scope is stopped.
    pub(crate) fn start_in<T>(
        &self,
        scope: ScopeId,
        start: impl FnOnce() -> (T, Event),
    ) -> Result<T, Cause> {
        self.with(|inner, after| {
            inner.check_open(scope, after)?;
            let (started, event) = start();
            inner.emit(event, after);
            Ok(started)
        })
    }

    /// The policy returned `result`, or panicked.
    fn returned(&self, result: Result<Arc<Message>>) {
        let result = result.map_err(Failure::new);
        self.with(|inner, after| {
            match inner.result {
                Some(_) => after.release(result),
                None => inner.result = Some(result),
            }
            inner.input(Input::Returned, after);
        });
    }

    /// Whether its start was given up before anything of it was to be journaled, or was not
    /// journaled. It is then over as soon as it is cleared away.
    pub(crate) fn is_given_up(&self) -> bool {
        self.inner.lock().given_up
    }

    /// Nothing more happens to the agent: release its id, fail the requests that wait on it, and
    /// tell those who wait for it.
    fn end(self: &Arc<Self>) {
        let mut after = After::default();
        self.end_with(&mut after);
        after.run();
    }

    /// The same, for an inbox no agent has taken. Does nothing to another.
    pub(crate) fn end_unstarted(self: &Arc<Self>) {
        let mut after = After::default();
        let unstarted = self.inner.lock();
        if unstarted.state.phase() == Phase::New {
            self.end_locked(unstarted, &mut after);
        }
        after.run();
    }

    /// The same, for an agent that [`Cx::for_test`](crate::Cx::for_test) made. Its sub-agents are
    /// told to stop. A write asked for is made first.
    pub(crate) fn end_test(self: &Arc<Self>) {
        self.with(|inner, after| {
            inner.hear(after);
            inner.scopes.stop(ROOT, Cause::ParentFinished, false, after);
            inner.left = true;
            if !inner.writing {
                after.end(self.clone());
            }
        });
    }

    pub(crate) fn end_with(self: &Arc<Self>, after: &mut After) {
        self.end_locked(self.inner.lock(), after);
    }

    fn end_locked(self: &Arc<Self>, mut inner: MutexGuard<'_, Inner>, after: &mut After) {
        if std::mem::replace(&mut inner.ended, true) {
            return;
        }
        inner.over = true;
        inner.listed = false;
        inner.state_closed(after);
        inner.fail_model_calls(&dropped_call(), after);
        inner.silent = true;
        let result = inner.result.clone().unwrap_or_else(|| Err(ended_without_result()));
        let (held, untaken) = (inner.held.take(), std::mem::take(&mut inner.untaken));
        let mut interrupted = std::mem::take(&mut inner.interrupted_late);
        interrupted.extend(
            inner.interrupts.drain().flat_map(|(_, waiting)| waiting).map(|(_, answer)| answer),
        );
        let late = inner.late_interrupt();
        // Before anyone learns of the end, as is its id below.
        drop(inner.reserved.take());
        after.release(inner.start.take());
        after.release_running(inner.running.take());
        drop(inner);
        // So that they can resume it.
        after.release(self.rt.router.retire(self, || {}));
        after.release_held(held);
        self.over.fire(after);
        after.release(untaken);
        for answer in interrupted {
            answer.give(late.clone(), after);
            after.release(answer);
        }
        after.release(late);
        self.finished.change(after, |finished| {
            finished.get_or_insert_with(|| {
                Guarded::new(result.map_err(|failure| failure.error.into_inner()))
            });
        });
    }

    /// End an inbox reserved while its agent is finished without running, and publish `finished`,
    /// which says so and is journaled. Its id is free for whoever sees that.
    pub(crate) fn finish_unstarted(self: &Arc<Self>, finished: Arc<Event>) {
        self.with(|inner, after| {
            inner.state_closed(after);
            let route = self.rt.router.retire(self, || self.rt.events.queue(finished, after));
            after.release(route);
        });
    }
}

fn ended_without_result() -> Failure {
    Failure::of_core(lost_task())
}

/// The error of an agent whose task its executor dropped.
fn lost_task() -> Error {
    Error::AgentTaskFailed("the agent's task ended without a result".into())
}

/// The error of a request whose future was dropped, which only a model call's events show.
fn dropped_call() -> Failure {
    Failure::of_core(Error::Failed("the call was dropped before it ended".into()))
}

impl Inner {
    /// Tell the kernel of a stop from above that it has not heard of. What the agent was told, and
    /// the runtime's flag, are what order such a stop among everything else that happens to it.
    fn hear(&mut self, after: &mut After) {
        self.hear_stop(after);
        if self.is_forced() {
            self.scopes.force(after);
        }
    }

    /// What is above it was stopped by force.
    fn is_forced(&self) -> bool {
        self.told.is_forced() || self.rt.is_forced()
    }

    fn hear_stop(&mut self, after: &mut After) {
        if self.state.stop().is_some() {
            return;
        }
        let cause = if self.state.phase() == Phase::New {
            // What stops a launch leaves the inbox for another.
            self.rt.is_shutting_down().then_some(Cause::ShutDown)
        } else if self.rt.is_shutting_down() {
            Some(self.told.cause_in_shutdown())
        } else {
            self.told.cause()
        };
        if let Some(cause) = cause {
            self.step(Input::Stop(cause), after);
        }
    }

    fn input(&mut self, input: Input, after: &mut After) {
        self.hear(after);
        self.step(input, after);
    }

    fn step(&mut self, input: Input, after: &mut After) {
        self.owed.push_back(input);
        self.settle(after);
    }

    /// Give the kernel every input it is owed.
    fn settle(&mut self, after: &mut After) {
        while let Some(input) = self.owed.pop_front() {
            if let Input::Written(_) = input {
                self.writing = false;
            }
            for effect in harness_kernel::step(&mut self.state, input) {
                self.perform(effect, after);
            }
        }
    }

    /// Request `op` is being written. Writes are made in the order they are asked for, and what an
    /// answered request or an ended call still has to write has been asked for. So what was kept
    /// for one that ended before `op` was made is of no more use.
    fn forget_before(&mut self, op: Ticket, after: &mut After) {
        self.returned.retain(|_, (_, newest)| *newest >= op);
        let (kept, over) = std::mem::take(&mut self.abandoned)
            .into_iter()
            .partition(|(_, newest, _): &(Ticket, Ticket, Failure)| *newest >= op);
        self.abandoned = kept;
        for (abandoned, _, error) in over {
            self.forget(abandoned, &error, after);
            after.release(error);
        }
    }

    fn ask(
        &mut self,
        asked: Asked,
        bodies: Vec<Body>,
        input: impl FnOnce(Ticket, &mut Ids) -> Input,
        after: &mut After,
    ) -> Ticket {
        // First, so that the request's ticket is still the next one when the kernel sees it.
        self.hear(after);
        // What was refused left its ids without a write.
        if !self.writing && self.has_unused_ids() {
            self.forget_ids();
        }
        self.ticket += 1;
        let op = self.ticket;
        self.waiting.insert(op, Waiter::new(asked));
        if !bodies.is_empty() {
            self.given.insert(op, bodies.into());
        }
        let input = input(op, &mut self.ids);
        self.step(input, after);
        op
    }

    /// Interrupt the work in progress, or the work that serves the delivery numbered `delivery`.
    fn interrupt(
        &mut self,
        delivery: Option<harness_kernel::DeliveryId>,
        note: Option<Arc<Message>>,
        after: &mut After,
    ) -> Arc<InterruptAnswer> {
        let bodies = note.iter().cloned().map(Body::Message).collect();
        let input = |op, ids: &mut Ids| {
            let note = note.map(|note| ids.shape(&note));
            match delivery {
                Some(delivery) => Input::InterruptDelivery { op, delivery, note },
                None => Input::Interrupt { op, note },
            }
        };
        let op = self.ask(Asked::Interrupt, bodies, input, after);
        let waiter = self.waiting.remove(&op).expect("it was just asked");
        let reported_by = match waiter.reply {
            Some(Err(error)) => return InterruptAnswer::given(Err(error)),
            Some(Ok(_)) => self.state.interrupt_of(delivery),
            None => Some(op),
        };
        let answer = Arc::<InterruptAnswer>::default();
        match reported_by {
            // One that was answered, and that the kernel still has, was reported.
            Some(first) if first != op && !self.interrupts.contains_key(&first) => {
                answer.give(Ok(Interrupt::Stopped), after);
            }
            Some(first) => self.await_report(first, Interrupt::Stopped, answer.clone()),
            None => self.unreported(answer.clone(), after),
        }
        answer
    }

    fn await_report(&mut self, of: Ticket, then: Interrupt, answer: Arc<InterruptAnswer>) {
        self.interrupts.entry(of).or_default().push((then, answer));
    }

    /// Nothing will report the interrupt whose caller waits for `answer`: its work has ended, or
    /// the agent is ending.
    fn unreported(&mut self, answer: Arc<InterruptAnswer>, after: &mut After) {
        if self.ended {
            answer.give(self.late_interrupt(), after);
        } else if !self.state.can_be_interrupted() {
            return self.interrupted_late.push(answer);
        } else if let Some(reporting) = self.state.reporting() {
            // An interrupt ended the work, and until its report is durable a resume goes on with
            // it.
            return self.await_report(reporting, Interrupt::AlreadyOver, answer);
        } else {
            answer.give(Ok(Interrupt::AlreadyOver), after);
        }
        after.release(answer);
    }

    /// What an interrupt that nothing reported before the agent's end came to.
    fn late_interrupt(&self) -> Result<Interrupt> {
        match &self.result {
            Some(Ok(_)) => Ok(Interrupt::AlreadyOver),
            // An earlier interrupt stopped the work, and nothing followed it.
            _ if self.failure.is_none() && self.state.history().is_interrupted() => {
                Ok(Interrupt::Stopped)
            }
            Some(Err(failure)) => Err((*failure.error).clone()),
            // Its start came to nothing.
            None => Err(match (&self.failure, self.state.stop()) {
                (Some(failure), _) => (*failure.error).clone(),
                (None, Some(cause)) => crate::error::CancelCause::from(cause).into(),
                (None, None) => lost_task(),
            }),
        }
    }

    /// Start the agent. A start the kernel refuses changes nothing here.
    fn launch(&mut self, launch: Launch, after: &mut After) -> Result<Ticket> {
        self.hear(after);
        if self.state.stop().is_some() {
            after.release(launch);
            return Err(Error::ShutDown);
        }
        let Launch { facts, start, spawned, seed, resumed, live, running } = launch;
        // The kernel is asked with a state apart, which holds what has reached the inbox so far.
        let mut state = State::new(facts.keep_parked);
        for _ in &self.inbox {
            harness_kernel::step(&mut state, Input::Deliver);
        }
        if self.state.is_inbox_closed() {
            harness_kernel::step(&mut state, Input::CloseInbox);
        }
        let op = self.ticket + 1;
        let (mut ids, mut restored) = (Ids::default(), Live::default());
        let input = match resumed {
            None => Input::Spawn { op, seed: ids.shapes(&seed) },
            Some(resumed) => {
                ids = resumed.ids;
                restored.history = Arc::new(resumed.history);
                restored.last_reply = resumed.last_reply;
                restored.instructions = resumed.instructions;
                Input::Resume { op, journal: resumed.entries, seed: ids.shapes(&seed) }
            }
        };
        let effects = harness_kernel::step(&mut state, input);
        if state.phase() == Phase::New {
            after.release((facts, start, live));
            after.release_running(Some(running));
            let refused = effects.into_iter().find_map(|effect| match effect {
                Effect::Reply { reply, .. } => reply.err(),
                _ => None,
            });
            return Err(match refused {
                Some(harness_kernel::Error::Invalid(invalid)) => {
                    let open = state.history().open();
                    broken_rule(Some(Asked::Start), invalid, || ids.names(open))
                }
                _ => Error::Closed,
            });
        }
        self.state = state;
        self.ticket = op;
        self.ids = ids;
        self.live = restored;
        self.facts = Some(facts);
        self.start = Some(Box::new(start));
        self.start_op = op;
        self.spawned = Some(spawned);
        self.reserved = Some(live);
        self.running = Some(running);
        self.waiting.insert(op, Waiter::new(Asked::Start));
        if !seed.is_empty() {
            self.given.insert(op, seed.into_iter().map(Body::Message).collect());
        }
        for effect in effects {
            self.perform(effect, after);
        }
        self.settle(after);
        Ok(op)
    }

    fn perform(&mut self, effect: Effect, after: &mut After) {
        match effect {
            Effect::Write(items) => {
                self.writing = true;
                let newest = items.iter().filter_map(|item| match item.source {
                    Source::Given(op) | Source::Interrupt(op) | Source::Cut(op) => Some(op),
                    Source::Returned { dispatch, .. } => Some(dispatch),
                    _ => None,
                });
                if let Some(newest) = newest.max() {
                    self.forget_before(newest, after);
                }
                let starts = matches!(items[..], [Item { entry: Entry::Spawned { .. }, .. }, ..]);
                let finishes =
                    matches!(items[..], [.., Item { entry: Entry::Finished { .. }, .. }]);
                if self.test && starts {
                    self.owed.push_back(Input::Written(Written::Durable));
                } else if let Some(lost) = self.lost.take_if(|_| !finishes) {
                    self.lose_changes(lost, after);
                    self.owed.push_back(Input::Written(Written::Failed));
                } else {
                    if let Some(lost) = self.lost.take() {
                        self.failure.get_or_insert(lost);
                    }
                    match self.batch(items, after) {
                        Ok(batch) => self.push_work(Work::Write(batch), after),
                        Err(missing) => {
                            self.lose_changes(missing.failure(), after);
                            self.owed.push_back(Input::Written(Written::Failed));
                        }
                    }
                }
            }
            Effect::Reply { op, reply } => self.reply(op, reply, after),
            Effect::Refused(_) => {}
            Effect::Queued(number) => {
                if let Some(mut delivery) = self.arriving.take() {
                    delivery.queued_as(DeliveryId::new(self.inbox_id, number));
                    self.inbox.push_back(delivery);
                }
            }
            Effect::Recover(call) => self.push_work(Work::Recover(call), after),
            Effect::StopRecovery => self.recovery.fire(after),
            Effect::Run(op) => {
                let scope = self.scopes.open(ROOT);
                match self.waiting.get_mut(&op) {
                    Some(waiter) => {
                        self.chains.insert(op, scope);
                        waiter.run = Some((scope, self.scopes.stop_of(scope)));
                        after.wake(waiter.waker.take());
                    }
                    None => self.leave(scope, after),
                }
            }
            Effect::Abort { op, cause } => {
                if let Some(scope) = self.chains.get(&op) {
                    self.scopes.stop(*scope, cause, false, after);
                }
            }
            Effect::StartCall { dispatch, call } => {
                let scope = self.scopes.open(ROOT);
                self.calls.insert((dispatch, call), CallRun { scope, cut: false, lost: false });
                self.push_work(Work::Call { dispatch, call }, after);
            }
            Effect::AbortCall { dispatch, call, cause } => {
                if let Some(run) = self.calls.get_mut(&(dispatch, call)) {
                    run.cut = true;
                    self.scopes.stop(run.scope, cause, false, after);
                }
            }
            Effect::Stopped(cause) => self.scopes.stop(ROOT, cause, self.is_forced(), after),
            Effect::CloseChildren(cause) => {
                self.scopes.stop(ROOT, cause, self.is_forced(), after);
                self.drop_deliveries(after);
                self.closing = true;
                self.children_closed();
            }
            Effect::Over { .. } => {
                self.over = true;
                match &mut self.pump {
                    Pump::Running(waker) => after.wake(waker.take()),
                    Pump::Idle | Pump::Lost => after.end(self.me.upgrade().expect("it is locked")),
                }
            }
        }
    }

    fn reply(&mut self, op: Ticket, reply: harness_kernel::Reply, after: &mut After) {
        let asked = self.waiting.get(&op).map(|waiter| waiter.asked);
        let reply = reply.map_err(|error| self.error(op, asked, error));
        after.release(self.failed.remove(&op));
        self.chains.remove(&op);
        if op == self.start_op
            && reply.is_ok()
            && let Some(start) = self.start.take()
        {
            self.push_work(Work::Policy(start), after);
        }
        // What a request that failed brought, or streamed, may be in a write that waits for the one
        // in progress.
        let kept = self.given.contains_key(&op) || self.cut.contains_key(&op);
        let ended = reply.as_ref().err().cloned().unwrap_or_else(dropped_call);
        if reply.is_err() && self.writing && kept {
            self.abandoned.push((op, self.ticket, ended));
        } else {
            self.forget(op, &ended, after);
        }
        for (then, answer) in self.interrupts.remove(&op).unwrap_or_default() {
            if let Ok(Done::Reported) = reply {
                answer.give(Ok(then), after);
                after.release(answer);
            } else {
                self.unreported(answer, after);
            }
        }
        if let Some(waiter) = self.waiting.get_mut(&op) {
            waiter.reply = Some(reply.map_err(|failure| failure.error.into_inner()));
            after.wake(waiter.waker.take());
        }
    }

    /// Nothing more is written for `op`. A model call that has not completed failed with `error`.
    fn forget(&mut self, op: Ticket, error: &Failure, after: &mut After) {
        self.given.remove(&op);
        self.cut.remove(&op);
        if let Some(ModelCallRun { call, turn, replied }) = self.model_calls.remove(&op) {
            self.model_call_failed(call, turn, error, after);
            for replied in replied {
                self.discard(replied.discarded());
            }
        }
    }

    /// Have the kernel, once it is given what it is owed, ask for `attempt` to be written.
    fn discard(&mut self, attempt: ModelAttemptDiscarded) {
        self.ticket += 1;
        let op = self.ticket;
        self.given.insert(op, VecDeque::from([Body::Attempt(attempt)]));
        self.owed.push_back(Input::Record { op });
    }

    /// `error`, the answer to what `asked` made, as core reports it.
    fn error(&mut self, op: Ticket, asked: Option<Asked>, error: harness_kernel::Error) -> Failure {
        use harness_kernel::Error as Kernel;
        Failure::of_core(match error {
            Kernel::Failed => {
                let unknown = || Error::Failed("the operation failed without an error".into());
                return self.failed.remove(&op).unwrap_or_else(|| Failure::of_core(unknown()));
            }
            Kernel::Journal | Kernel::AlreadyJournaled | Kernel::Stale => {
                let broken = || Error::Journal("a write broke a rule of the history".into());
                return self.failure.get_or_insert_with(|| Failure::of_core(broken())).clone();
            }
            Kernel::Dropped => return dropped_call(),
            Kernel::Invalid(invalid) => self.invalid(op, asked, invalid),
            Kernel::Stopped(cause) if asked == Some(Asked::Start) => {
                crate::error::CancelCause::from(cause).into()
            }
            Kernel::Stopped(_) | Kernel::CallOver => Error::Cancelled,
            Kernel::Interrupted => Error::Interrupted,
            Kernel::Closed | Kernel::UsedTicket => Error::Closed,
            Kernel::NotKept => Error::Failed(
                "the agent does not keep parked calls: see `Agent::keep_parked_calls`".into(),
            ),
            Kernel::AlreadyParked => Error::Failed("the call is already parked".into()),
            Kernel::UnknownDelivery => {
                Error::Failed("the agent's inbox never held this delivery".into())
            }
        })
    }

    fn invalid(&self, op: Ticket, asked: Option<Asked>, invalid: Invalid) -> Error {
        if invalid.rule == Rule::CheckpointOpen
            && let Some(Body::Context { messages, .. }) =
                self.given.get(&op).and_then(VecDeque::front)
        {
            let open = unanswered(messages).into_iter().map(|tool_use| tool_use.id.clone());
            return Error::UnansweredToolUses(open.collect());
        }
        broken_rule(asked, invalid, || self.ids.names(self.state.history().open()))
    }

    /// The future waiting for `op` was dropped.
    fn dropped(&mut self, op: Ticket, after: &mut After) {
        if op == self.start_op && !self.start_written {
            // Nothing is journaled, so the agent is left as it was.
            self.given_up = true;
            self.input(Input::Stop(Cause::Cancelled), after);
        }
        self.input(Input::Drop(op), after);
    }

    /// Answer the kernel once the sub-agents it asked to close have.
    fn children_closed(&mut self) {
        if self.closing && self.scopes.is_empty(ROOT) {
            self.owed.push_back(Input::ChildrenClosed);
        }
    }

    fn drop_deliveries(&mut self, after: &mut After) {
        for delivery in std::mem::take(&mut self.inbox) {
            let dropped = DeliveryDropped {
                agent: self.id,
                from: delivery.from(),
                correlation: delivery.correlation(),
                reason: DropReason::Finished,
            };
            if !self.test {
                self.emit(dropped, after);
            }
            self.untaken.push(delivery);
        }
    }

    /// Close an inbox whose agent is over or never started.
    fn state_closed(&mut self, after: &mut After) {
        self.step(Input::CloseInbox, after);
        self.drop_deliveries(after);
    }

    fn emit(&mut self, event: impl Into<Event>, after: &mut After) {
        if self.silent {
            return;
        }
        self.rt.events.queue(Arc::new(event.into()), after);
    }

    /// The model calls that have not completed failed with `error`.
    fn fail_model_calls(&mut self, error: &Failure, after: &mut After) {
        let runs = self.model_calls.drain();
        let mut calls: Vec<_> = runs.map(|(_, run)| (run.call, run.turn)).collect();
        calls.sort_unstable();
        for (call, turn) in calls {
            self.model_call_failed(call, turn, error, after);
        }
    }

    fn model_call_failed(
        &mut self,
        call: u64,
        turn: Option<u32>,
        error: &Failure,
        after: &mut After,
    ) {
        let error = error.text.clone();
        self.emit(ModelCallFailed { agent: self.id, call, turn, error }, after);
    }

    fn push_work(&mut self, work: Work, after: &mut After) {
        match &mut self.pump {
            Pump::Lost => return self.undone(work, after),
            Pump::Running(waker) => after.wake(waker.take()),
            Pump::Idle => {}
        }
        self.work.push_back(work);
    }
}

/// The error of what `asked` made, which breaks a rule. `open` names the tool uses that have no
/// results.
fn broken_rule(
    asked: Option<Asked>,
    invalid: Invalid,
    open: impl FnOnce() -> Vec<String>,
) -> Error {
    if invalid.rule == Rule::Unanswered {
        let open = open();
        if !open.is_empty() {
            return Error::UnansweredToolUses(open);
        }
    }
    let why = crate::shape::broken(invalid.rule);
    match asked {
        Some(Asked::Start) => Error::InvalidSpawn(format!(
            "message {} of the messages it starts with cannot be appended: {why}",
            invalid.at
        )),
        Some(Asked::Checkpoint | Asked::Context) => {
            Error::Failed(format!("invalid context checkpoint: {why}"))
        }
        Some(Asked::Call | Asked::Sample) => Error::Failed(format!("invalid model reply: {why}")),
        Some(Asked::Interrupt) => Error::Failed(format!("invalid interrupt note: {why}")),
        _ => Error::Failed(format!("the message cannot be appended: {why}")),
    }
}
