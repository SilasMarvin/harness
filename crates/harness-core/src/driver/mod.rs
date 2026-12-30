//! One agent: its kernel state in one mutex, and what core holds for it.
//!
//! The kernel decides the agent's history rules, the order of everything it does, what stopped it
//! and what becomes of an interrupt. A [`Driver`] tells it what happens and carries out the effects
//! it answers with, before the lock is released. Nothing done under the lock waits, runs code of
//! the agent's own, or takes the lock of an agent above this one; [`After`] holds what must wait
//! until it is free.

mod batch;
mod pump;
mod scopes;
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
use harness_kernel::Item;
use harness_kernel::Outcome as Done;
use harness_kernel::Phase;
use harness_kernel::Receive;
use harness_kernel::Request;
use harness_kernel::State;
use harness_kernel::Ticket;
use harness_kernel::Written;
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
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
pub(crate) use self::waiting::Asked;
use self::waiting::Waiter;
pub(crate) use self::waiting::Waiting;
use crate::after::After;
use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::depth::checked_content;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentSpawned;
use crate::event::DeliveryDropped;
use crate::event::DropReason;
use crate::event::ModelCallFailed;
use crate::harness::LiveAgent;
use crate::harness::LiveReservation;
use crate::harness::RuntimeShared;
use crate::id::AgentId;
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

/// One agent, from the reservation of its inbox to its finish.
pub(crate) struct Driver {
    pub(crate) id: AgentId,
    /// Names its inbox in a [`DeliveryId`].
    inbox: Uuid,
    pub(crate) rt: Arc<RuntimeShared>,
    /// Cancelled once the agent is stopped, or its policy has returned.
    pub(crate) stopped: CancellationToken,
    /// Cancelled once nothing more happens to the agent, or its reservation is dropped.
    pub(crate) over: CancellationToken,
    /// The agent's result, once it has finished.
    finished: watch::Sender<Option<Result<Arc<Message>>>>,
    inner: Mutex<Inner>,
}

/// What a spawn fixes about an agent for its run.
pub(crate) struct Facts {
    pub(crate) name: Option<String>,
    pub(crate) lineage: Lineage,
    pub(crate) lifetime: Lifetime,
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
    pub(crate) policy: Arc<dyn Policy>,
    pub(crate) session: Session,
    /// How many messages of the history the start brings.
    pub(crate) brought: usize,
}

/// All a start gives the agent.
pub(crate) struct Launch {
    pub(crate) facts: Arc<Facts>,
    pub(crate) start: Start,
    pub(crate) spawned: AgentSpawned,
    pub(crate) keep_parked: bool,
    /// The messages the start appends.
    pub(crate) seed: Vec<Arc<Message>>,
    pub(crate) resumed: Option<Resumed>,
    pub(crate) live: LiveReservation,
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
}

/// What a tool call returned: its content, and whether it is an error.
type Answer = (Content, bool);

struct Inner {
    me: Weak<Driver>,
    id: AgentId,
    rt: Arc<RuntimeShared>,
    state: State,
    ticket: Ticket,
    /// Inputs that carrying out an effect gave rise to.
    owed: VecDeque<Input>,
    waiting: HashMap<Ticket, Waiter>,
    ids: Ids,

    /// What a request brought, until the kernel asks for it to be written.
    given: HashMap<Ticket, VecDeque<Body>>,
    /// The text a model call had streamed when it ended.
    cut: HashMap<Ticket, String>,
    /// The error a middleware chain ended with.
    failed: HashMap<Ticket, Error>,
    returned: HashMap<(Ticket, CallId), Answer>,
    recovered: HashMap<CallId, Answer>,
    /// Requests that are answered, though what they brought may still be written.
    abandoned: Vec<Ticket>,
    /// A write is in progress. While none is, none waits to be made.
    writing: bool,
    /// The number and turn of each model call that has not completed or failed.
    model_calls: HashMap<Ticket, (u64, Option<u32>)>,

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

    live: Live,
    /// What the write in progress changes, once it is durable.
    changes: Vec<Change>,

    /// Set when the agent starts.
    facts: Option<Arc<Facts>>,
    start: Option<Box<Start>>,
    start_op: Ticket,
    /// The start's write has been asked for.
    start_written: bool,
    spawned: Option<AgentSpawned>,
    instructions: Option<Arc<Message>>,
    recovery: CancellationToken,
    /// Its `AgentSpawned` is journaled, and it is not over.
    listed: bool,
    /// An agent that [`Cx::for_test`](crate::Cx::for_test) made. Its spawn is not journaled, and
    /// it does not finish.
    test: bool,
    held: Option<Held>,
    reserved: Option<LiveReservation>,

    work: VecDeque<Work>,
    pump: Pump,

    /// The policy's result, and then the agent's.
    result: Option<Result<Arc<Message>>>,
    /// The write in progress is the agent's last.
    finishing: bool,
    /// The error of the first write that failed.
    failure: Option<Error>,
    /// Nothing more happens to it.
    over: bool,
    /// Those who wait for its end have been told.
    ended: bool,
}

impl Driver {
    /// An agent that has not started. Its inbox takes deliveries.
    pub(crate) fn new(rt: Arc<RuntimeShared>, id: AgentId) -> Arc<Self> {
        let stopped = CancellationToken::new();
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
                live: Live::default(),
                changes: Vec::new(),
                facts: None,
                start: None,
                start_op: 0,
                start_written: false,
                spawned: None,
                instructions: None,
                recovery: CancellationToken::new(),
                listed: false,
                test: false,
                held: None,
                reserved: None,
                work: VecDeque::new(),
                pump: Pump::Idle,
                result: None,
                finishing: false,
                failure: None,
                over: false,
                ended: false,
            };
            Self {
                id,
                inbox: inbox_id,
                rt,
                stopped,
                over: CancellationToken::new(),
                finished: watch::channel(None).0,
                inner: Mutex::new(inner),
            }
        })
    }

    /// Change the agent under its lock, then do what that leaves to do.
    fn with<T>(&self, change: impl FnOnce(&mut Inner, &mut After) -> T) -> T {
        let mut after = After::default();
        let result = change(&mut self.inner.lock(), &mut after);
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
                let bodies = vec![Body::Context(replacement.clone())];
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

    /// [`stop`](Self::stop), from a change to the agent it belongs to.
    fn stop_with(&self, cause: Cause, after: &mut After) {
        self.inner.lock().input(Input::Stop(cause), after);
    }

    /// Interrupt the agent's work, or the work that serves `delivery`.
    pub(crate) fn interrupt(
        &self,
        delivery: Option<DeliveryId>,
        note: Option<Content>,
    ) -> Result<()> {
        let note = match note.filter(|note| !note.is_empty()) {
            Some(note) => {
                let note = checked_content(note, "the interrupt's note")?;
                Some(Arc::new(Message::new(Role::User, note)))
            }
            None => None,
        };
        let bodies = note.iter().cloned().map(Body::Message).collect();
        let answered = self.ask_now(Asked::Interrupt, bodies, |op, ids| {
            let note = note.map(|note| ids.shape(&note));
            match delivery {
                Some(delivery) => {
                    let delivery = delivery.number_in(self.inbox);
                    Input::InterruptDelivery { op, delivery, note }
                }
                None => Input::Interrupt { op, note },
            }
        });
        answered.unwrap_or(Ok(Done::Reported)).map(drop)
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
            inner.shut_down(after);
            inner.state.stop()
        })
    }

    pub(crate) fn turn(&self) -> u32 {
        self.inner.lock().state.history().turns()
    }

    pub(crate) fn live(&self) -> Live {
        let inner = self.inner.lock();
        Live { interrupted: inner.state.history().is_interrupted(), ..inner.live.clone() }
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
        let mut finished = self.finished.subscribe();
        let result = finished.wait_for(Option::is_some).await.map(|result| result.clone());
        result.ok().flatten().expect("the driver holds the sender")
    }

    /// The operation's middleware chain ended with `end`, which brings `bodies`, or with `error`.
    pub(crate) fn chain_ended(
        &self,
        op: Ticket,
        text: String,
        ended: Result<Vec<Body>>,
        input: impl FnOnce(&mut Ids) -> Input,
    ) {
        self.with(|inner, after| {
            // First and once, since hearing of it forgets what no write is to use.
            inner.shut_down(after);
            match ended {
                Ok(bodies) => _ = inner.given.insert(op, bodies.into()),
                Err(error) => _ = inner.failed.insert(op, error),
            }
            inner.cut.insert(op, text);
            let input = input(&mut inner.ids);
            inner.step(input, after);
        });
    }

    /// A model call starts: what [`ModelCallFailed`] will say of it if it does not complete.
    pub(crate) fn model_call_started(&self, op: Ticket, call: u64, turn: Option<u32>) {
        self.with(|inner, after| {
            inner.model_calls.insert(op, (call, turn));
            let started = crate::event::ModelCallStarted { agent: inner.id, call, turn };
            inner.emit(started, after);
        });
    }

    /// The policy returned `result`, or panicked.
    fn returned(&self, result: Result<Arc<Message>>) {
        self.with(|inner, after| {
            inner.result.get_or_insert(result);
            inner.input(Input::Returned, after);
        });
    }

    /// Nothing more happens to the agent: release its id, fail the requests that wait on it, and
    /// tell those who wait for it.
    pub(crate) fn end(self: &Arc<Self>) {
        let ended = self.with(|inner, after| {
            if std::mem::replace(&mut inner.ended, true) {
                return None;
            }
            inner.over = true;
            inner.listed = false;
            inner.state_closed(after);
            for (_, (call, turn)) in std::mem::take(&mut inner.model_calls) {
                inner.model_call_failed(call, turn, &dropped_call(), after);
            }
            let ends = (inner.held.take(), inner.reserved.take(), inner.result.clone());
            Some((ends, inner.start.take()))
        });
        let Some(((held, reserved, result), start)) = ended else { return };
        // Before anyone learns of the end, so that they can resume it.
        self.rt.router.unregister(self.id);
        self.over.cancel();
        drop(reserved);
        drop(held);
        self.finished.send_replace(Some(result.unwrap_or_else(|| Err(ended_without_result()))));
        // Last, since dropping a policy may panic.
        drop(start);
    }
}

fn ended_without_result() -> Error {
    Error::AgentTaskFailed("the agent's task ended without a result".into())
}

/// The error of a request whose future was dropped, which only a model call's events show.
fn dropped_call() -> Error {
    Error::Failed("the call was dropped before it ended".into())
}

impl Inner {
    /// Tell the kernel of a shutdown it has not heard of. The runtime's flag is what orders a
    /// shutdown among everything else that happens to its agents.
    fn shut_down(&mut self, after: &mut After) {
        if self.rt.is_shutting_down() && self.state.stop().is_none() {
            self.step(Input::Stop(Cause::ShutDown), after);
        }
    }

    fn input(&mut self, input: Input, after: &mut After) {
        self.shut_down(after);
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
        if !self.writing {
            self.cut.clear();
            self.returned.clear();
            for op in std::mem::take(&mut self.abandoned) {
                self.forget(op, &dropped_call(), after);
            }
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
        self.shut_down(after);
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

    /// See [`Driver::launch`].
    fn launch(&mut self, launch: Launch, after: &mut After) -> Result<Ticket> {
        if self.ended && self.state.phase() == Phase::New {
            // Only a shutdown ends an inbox that is still reserved.
            after.release(launch);
            return Err(Error::ShutDown);
        }
        if self.state.phase() != Phase::New {
            after.release(launch);
            return Err(Error::InvalidSpawn(format!(
                "reserved inbox {} already belongs to an agent",
                self.id
            )));
        }
        let Launch { facts, start, spawned, keep_parked, seed, resumed, live } = launch;
        if keep_parked {
            self.keep_parked(after);
        }
        self.facts = Some(facts);
        self.start = Some(Box::new(start));
        self.spawned = Some(spawned);
        self.reserved = Some(live);
        let mut entries = None;
        if let Some(resumed) = resumed {
            self.ids = resumed.ids;
            let history = Arc::new(resumed.history);
            self.live = Live { history, last_reply: resumed.last_reply, ..Live::default() };
            self.instructions = resumed.instructions;
            entries = Some(resumed.entries);
        }
        let shapes = self.ids.shapes(&seed);
        let bodies = seed.into_iter().map(Body::Message).collect();
        self.start_op = self.ticket + 1;
        let input = |op, _: &mut Ids| match entries {
            None => Input::Spawn { op, seed: shapes },
            Some(journal) => Input::Resume { op, journal, seed: shapes },
        };
        let op = self.ask(Asked::Start, bodies, input, after);
        if self.state.phase() != Phase::New {
            return Ok(op);
        }
        let refused = self.waiting.remove(&op).and_then(|waiter| waiter.reply);
        after.release(self.start.take());
        after.release(self.reserved.take());
        after.release(self.facts.take());
        self.live = Live::default();
        Err(refused.and_then(Result::err).unwrap_or(Error::Closed))
    }

    /// Have the kernel keep parked calls. What has reached the agent's inbox so far does not depend
    /// on it.
    fn keep_parked(&mut self, after: &mut After) {
        let stop = self.state.stop();
        let closed = self.state.is_inbox_closed();
        let mut state = State::new(true);
        for _ in &self.inbox {
            harness_kernel::step(&mut state, Input::Deliver);
        }
        if closed {
            harness_kernel::step(&mut state, Input::CloseInbox);
        }
        self.state = state;
        if let Some(cause) = stop {
            self.step(Input::Stop(cause), after);
        }
    }

    fn perform(&mut self, effect: Effect, after: &mut After) {
        match effect {
            Effect::Write(items) => {
                self.writing = true;
                let starts = matches!(items[..], [Item { entry: Entry::Spawned { .. }, .. }, ..]);
                if self.test && starts {
                    self.owed.push_back(Input::Written(Written::Durable));
                } else {
                    let batch = self.batch(items);
                    self.push_work(Work::Write(batch), after);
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
            Effect::StopRecovery => after.cancel(self.recovery.clone()),
            Effect::Run(op) => {
                let scope = self.scopes.open(ROOT);
                match self.waiting.get_mut(&op) {
                    Some(waiter) => {
                        self.chains.insert(op, scope);
                        waiter.run = Some((scope, self.scopes.token(scope)));
                        after.wake(waiter.waker.take());
                    }
                    None => self.scopes.leave(scope, after),
                }
            }
            Effect::Abort { op, cause } => {
                if let Some(scope) = self.chains.get(&op) {
                    self.scopes.stop(*scope, cause, after);
                }
            }
            Effect::StartCall { dispatch, call } => {
                let scope = self.scopes.open(ROOT);
                self.calls.insert((dispatch, call), CallRun { scope, cut: false });
                self.push_work(Work::Call { dispatch, call }, after);
            }
            Effect::AbortCall { dispatch, call, cause } => {
                if let Some(run) = self.calls.get_mut(&(dispatch, call)) {
                    run.cut = true;
                    self.scopes.stop(run.scope, cause, after);
                }
            }
            Effect::Stopped(cause) => self.scopes.stop(ROOT, cause, after),
            Effect::CloseChildren(cause) => {
                self.scopes.stop(ROOT, cause, after);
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
        let dropped = reply == Err(harness_kernel::Error::Dropped);
        let reply = reply.map_err(|error| self.error(op, asked, error));
        self.failed.remove(&op);
        self.chains.remove(&op);
        if op == self.start_op
            && reply.is_ok()
            && let Some(start) = self.start.take()
        {
            self.push_work(Work::Policy(start), after);
        }
        // What a dropped request brought may be in a write that waits for the one in progress.
        if dropped && self.writing && self.given.contains_key(&op) {
            self.abandoned.push(op);
        } else {
            let ended = reply.as_ref().err().cloned().unwrap_or_else(dropped_call);
            self.forget(op, &ended, after);
        }
        if let Some(waiter) = self.waiting.get_mut(&op) {
            waiter.reply = Some(reply);
            after.wake(waiter.waker.take());
        }
    }

    /// Nothing more is written for `op`. A model call that has not completed failed with `error`.
    fn forget(&mut self, op: Ticket, error: &Error, after: &mut After) {
        self.given.remove(&op);
        if let Some((call, turn)) = self.model_calls.remove(&op) {
            self.model_call_failed(call, turn, error, after);
        }
    }

    /// `error`, the answer to what `asked` made, as core reports it.
    fn error(&mut self, op: Ticket, asked: Option<Asked>, error: harness_kernel::Error) -> Error {
        use harness_kernel::Error as Kernel;
        match error {
            Kernel::Invalid(invalid) => self.invalid(op, asked, invalid),
            Kernel::Stopped(cause) if asked == Some(Asked::Start) => {
                crate::error::CancelCause::from(cause).into()
            }
            Kernel::Stopped(_) | Kernel::CallOver => Error::Cancelled,
            Kernel::Interrupted => Error::Interrupted,
            Kernel::Failed => self.failed.remove(&op).unwrap_or(Error::Cancelled),
            Kernel::Journal | Kernel::AlreadyJournaled | Kernel::Stale => self
                .failure
                .get_or_insert_with(|| Error::Journal("a write broke a rule of the history".into()))
                .clone(),
            Kernel::Dropped => dropped_call(),
            Kernel::Closed | Kernel::UsedTicket => Error::Closed,
            Kernel::NotKept => Error::Failed(
                "the agent does not keep parked calls: see `Agent::keep_parked_calls`".into(),
            ),
            Kernel::AlreadyParked => Error::Failed("the call is already parked".into()),
            Kernel::UnknownDelivery => {
                Error::Failed("the agent's inbox never held this delivery".into())
            }
        }
    }

    fn invalid(&self, op: Ticket, asked: Option<Asked>, invalid: harness_kernel::Invalid) -> Error {
        if invalid.rule == harness_kernel::Rule::CheckpointOpen
            && let Some(Body::Context(messages)) = self.given.get(&op).and_then(VecDeque::front)
        {
            let open = unanswered(messages).into_iter().map(|tool_use| tool_use.id.clone());
            return Error::UnansweredToolUses(open.collect());
        }
        let open = self.state.history().open();
        let why = crate::shape::broken(invalid.rule);
        if invalid.rule == harness_kernel::Rule::Unanswered && !open.is_empty() {
            return Error::UnansweredToolUses(self.ids.names(open));
        }
        match asked {
            Some(Asked::Start) => Error::InvalidSpawn(format!(
                "message {} of the messages it starts with cannot be appended: {why}",
                invalid.at
            )),
            Some(Asked::Checkpoint | Asked::Context) => {
                Error::Failed(format!("invalid context checkpoint: {why}"))
            }
            Some(Asked::Call | Asked::Sample) => {
                Error::Failed(format!("invalid model reply: {why}"))
            }
            Some(Asked::Interrupt) => Error::Failed(format!("invalid interrupt note: {why}")),
            _ => Error::Failed(format!("the message cannot be appended: {why}")),
        }
    }

    /// The future waiting for `op` was dropped.
    fn dropped(&mut self, op: Ticket, after: &mut After) {
        if op == self.start_op && !self.start_written {
            // Nothing is journaled, so the agent is left as it was.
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
            after.release(delivery);
        }
    }

    /// Close an inbox whose agent is over or never started.
    fn state_closed(&mut self, after: &mut After) {
        self.step(Input::CloseInbox, after);
        self.drop_deliveries(after);
    }

    fn emit(&mut self, event: impl Into<Event>, after: &mut After) {
        self.rt.events.queue(Arc::new(event.into()), after);
    }

    fn model_call_failed(
        &mut self,
        call: u64,
        turn: Option<u32>,
        error: &Error,
        after: &mut After,
    ) {
        let error = error.to_string();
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
