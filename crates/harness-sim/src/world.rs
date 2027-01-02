//! The state one run shares: the journal's records, which operations have happened and how each
//! went wrong, and everything seen so far, in order. The checks and the trace read only that.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::future::Future;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::AbortHandle;
use futures::future::Abortable;
use futures::future::Either;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::CancelCause;
use harness_core::Content;
use harness_core::DeliveryId;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::ErrorKind;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::InboxReservation;
use harness_core::Interrupt;
use harness_core::Interrupting;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::RedactedThinking;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_core::text_content;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agent;
use crate::journal::SimJournal;
use crate::plan::At;
use crate::plan::Fault;
use crate::plan::Faults;
use crate::plan::Io;
use crate::plan::Micros;
use crate::plan::Note;
use crate::plan::Plan;
use crate::rng::chance;
use crate::rng::hash;
use crate::rng::hash_str;
use crate::sched::Sim;
use crate::sched::quiet;

/// The most acts a run does.
const MOST_ACTS: u32 = 400;
/// The most agents a run starts, so that agents which spawn each other stop.
const MOST_AGENTS: u32 = 12;

/// The capacity of a subscription that cannot hold what a run emits.
pub const SMALL: usize = 4;

/// The queue of a subscription that is to miss nothing.
pub const ROOM: NonZeroUsize = NonZeroUsize::new(100_000).unwrap();

/// Something seen, when, and since which start of the process.
#[derive(Clone, Debug)]
pub struct Seen {
    pub at: Micros,
    pub phase: usize,
    pub what: What,
}

#[derive(Clone, Debug)]
pub enum What {
    Note(String),
    /// An operation starts, with what is about to go wrong with it.
    Io {
        key: String,
        fault: Option<Fault>,
    },
    /// `Journal::append` is called.
    Append {
        runtime: usize,
        agent: AgentId,
        events: Vec<Arc<Event>>,
    },
    /// The first `kept` events of the append seen at `append` are in the journal.
    Kept {
        append: usize,
        kept: usize,
    },
    /// The append seen at `append` returned.
    Appended {
        append: usize,
        ok: bool,
    },
    PolicyStarted {
        runtime: usize,
        agent: AgentId,
        state: Live,
    },
    PolicyEnded {
        runtime: usize,
        agent: AgentId,
        state: Live,
        result: Result<Arc<Message>, Error>,
        cause: Option<CancelCause>,
        panicked: bool,
    },
    /// A policy of the simulator's own calls its session.
    Session {
        agent: AgentId,
        call: &'static str,
        /// The number of the call.
        op: u64,
    },
    SessionEnded {
        agent: AgentId,
        call: &'static str,
        error: Option<Error>,
        /// The number of the call.
        op: u64,
        /// How much had been seen when the poll that returned it began. What it returns, and what
        /// the session then shows, is of some moment since.
        since: usize,
    },
    /// It dropped the call before it ended.
    SessionDropped {
        agent: AgentId,
        call: &'static str,
        /// The number of the call.
        op: u64,
    },
    /// What was seen to be dropped at `dropped`, just before core learned of it, is gone. Others
    /// may have run meanwhile.
    Gone {
        dropped: usize,
    },
    /// The agent asked its context middleware for a history to send.
    ContextUpdate {
        agent: AgentId,
    },
    /// A call of the simulator's context or model middleware starts.
    LayerStarted {
        agent: AgentId,
        call: u64,
    },
    /// The policy is about to make a request that lets the model call only these tools.
    Offering {
        agent: AgentId,
        tools: Vec<String>,
    },
    /// The provider is called.
    ModelCall {
        agent: AgentId,
        /// The number that the text of its reply holds.
        answer: u64,
        messages: Vec<Arc<Message>>,
        tools: Vec<String>,
    },
    /// The provider refuses a request that sends back reasoning it bound to something else.
    RefusedReasoning {
        agent: AgentId,
        why: String,
    },
    /// A stream yields a provider's error.
    StreamFailed {
        agent: AgentId,
    },
    /// The provider streams a piece of text.
    Streamed {
        agent: AgentId,
        text: String,
    },
    ToolStarted {
        agent: AgentId,
        call: u64,
        tool_use: Option<String>,
        invoked: bool,
        must_finish: bool,
        input: Arc<Value>,
    },
    /// `None` when the tool was dropped before it returned.
    ToolEnded {
        agent: AgentId,
        call: u64,
        result: Option<Result<String, String>>,
        /// Its token was cancelled by then.
        stopped: bool,
    },
    /// A call of the simulator's context or model middleware ended: it returned or panicked, or
    /// was dropped.
    LayerEnded {
        call: u64,
        returned: bool,
    },
    /// A token a tool handed out, looked at some time after the tool ended.
    Token {
        agent: AgentId,
        call: u64,
        cancelled: bool,
    },
    /// `Cx::invoke_tool` returned the tool's result, as text.
    Invoked {
        agent: AgentId,
        /// The run of the agent that made it: where its policy was seen to start.
        run: usize,
        /// Whether it failed as one whose call was stopped.
        stopped: bool,
        result: Result<String, String>,
    },
    /// The write of the mark `number` was asked for with `Cx::record`.
    Recording {
        agent: AgentId,
        number: u64,
    },
    /// `Cx::record` of the mark `number` returned.
    Recorded {
        runtime: usize,
        agent: AgentId,
        number: u64,
        ok: bool,
    },
    /// `call`, which is not of a session, failed.
    Refused {
        call: &'static str,
        error: Error,
    },
    /// `Cx::emit` of the mark `number` returned.
    Emitted {
        runtime: usize,
        agent: AgentId,
        number: u64,
        error: Option<Error>,
    },
    /// A wait for a delivery through a `Cx`, by the agent's policy with its own, or else by a call.
    Awaiting {
        agent: AgentId,
        /// Where that policy was seen to start.
        run: usize,
        own: bool,
        wait: u64,
    },
    Awaited {
        agent: AgentId,
        run: usize,
        wait: u64,
        result: Outcome<()>,
    },
    /// `Cx::sleep` is called.
    Sleeping {
        sleep: u64,
        micros: Micros,
    },
    /// It ended, or was dropped before it was `over`.
    Slept {
        sleep: u64,
        over: bool,
    },
    /// `Session::try_recv` returned, having taken a delivery or found none.
    Tried {
        agent: AgentId,
        took: bool,
    },
    /// `Cx::parked` is called, in the tool call `call` if it is one.
    Parking {
        agent: AgentId,
        call: Option<u64>,
        park: u64,
    },
    /// What it guards starts.
    ParkBegun {
        park: u64,
    },
    /// What it guards ended.
    ParkOver {
        park: u64,
    },
    ParkEnded {
        park: u64,
        result: Outcome<()>,
    },
    /// Something that nests too deep was to be journaled or sent with `Cx::record` or `Cx::emit`,
    /// or was the `content` of a message.
    TookTooDeep {
        agent: AgentId,
        content: bool,
        error: Option<Error>,
    },
    Recovering {
        agent: AgentId,
    },
    Recovered {
        agent: AgentId,
    },
    Spawning {
        runtime: usize,
        label: String,
        parent: Option<AgentId>,
        /// Where the policy of the parent whose `Cx` it uses was seen to start.
        run: usize,
        lifetime: Lifetime,
        /// The call of a tool or of middleware it is spawned under.
        call: Option<u64>,
        /// The history it is to start with.
        seed: Vec<Arc<Message>>,
        /// The id of the reservation it is to take, if one was made under a number.
        into: Option<AgentId>,
    },
    /// What the spawn middleware is told: how many agents live, the one being started included.
    Counted {
        runtime: usize,
        live: usize,
    },
    Spawned {
        spawn: usize,
        result: Outcome<AgentId>,
    },
    Resuming {
        runtime: usize,
        agent: AgentId,
        /// The text of the instructions and of the prompt it is resumed with.
        instructions: Option<String>,
        prompt: Option<String>,
        /// As for a spawn: none of these for one through the harness.
        parent: Option<AgentId>,
        run: usize,
        lifetime: Lifetime,
        call: Option<u64>,
    },
    Resumed {
        resume: usize,
        result: Outcome<()>,
    },
    /// `Cx::call_agent` gave the sub-agent `key` of call `call` this id, and it is to run.
    CallAgent {
        runtime: usize,
        agent: AgentId,
        call: Option<u64>,
        key: u8,
        id: AgentId,
    },
    /// The resume seen at `start` is of a sub-agent that is run so.
    CallAgentResumed {
        start: usize,
    },
    /// How that sub-agent ended: the text of its answer or of its failure.
    CallAgentEnded {
        /// Where it was seen to begin.
        run: usize,
        result: Outcome<Result<String, String>>,
    },
    /// `Harness::abandon` is called.
    Abandoning {
        runtime: usize,
        agent: AgentId,
    },
    Abandoned {
        abandon: usize,
        agent: AgentId,
        result: Outcome<()>,
    },
    /// Right after a spawn or a resume returned: whether the agent can be reached.
    Reachable {
        agent: AgentId,
        reached: bool,
    },
    /// `AgentHandle::join` returned, of the agent the spawn or resume seen at `start` started.
    Joined {
        agent: AgentId,
        start: usize,
        result: Result<Arc<Message>, Error>,
    },
    /// No join of that agent would return, although nothing can run.
    Unjoined {
        agent: AgentId,
    },
    Stopping {
        runtime: usize,
        stop: Stopping,
    },
    /// Whether the agent was listed right after the interrupt seen at `stop`, if there was a list
    /// to look at, and whether it was listed as waiting for input then or some time before.
    Interrupted {
        stop: usize,
        listed: Option<bool>,
        waiting: Option<bool>,
    },
    /// What the interrupt seen at `stop`, which was not refused, said became of the work.
    BecameOf {
        stop: usize,
        result: Result<Interrupt, Error>,
    },
    /// The operation seen at `stop` returned.
    Stopped {
        stop: usize,
        ok: bool,
    },
    /// The agents whose token was not cancelled right after the cancel seen at `stop` returned,
    /// and of those, once nothing else could run, the ones whose token still was not.
    Uncancelled {
        stop: usize,
        settled: bool,
        agents: Vec<AgentId>,
    },
    /// The model's tool uses whose calls the cancelled agent was reported to start after the
    /// cancel seen at `stop` had returned.
    StartedAfter {
        stop: usize,
        agent: AgentId,
        tool_uses: Vec<String>,
    },
    Sending {
        runtime: usize,
        token: String,
        to: AgentId,
        from: AgentId,
    },
    /// The send of `token` returned, with its place in the recipient's inbox if that took it.
    Sent {
        token: String,
        id: Option<DeliveryId>,
    },
    Requesting {
        runtime: usize,
        token: String,
        to: AgentId,
        from: AgentId,
        wait: Option<Micros>,
        /// Made on the task of an agent's policy or of one of its tool calls.
        blocks: bool,
    },
    Answered {
        token: String,
        result: Outcome<String>,
    },
    Replied {
        token: String,
        ok: bool,
    },
    /// `agent`, or an endpoint, received a delivery.
    Took {
        agent: AgentId,
        token: String,
        from: AgentId,
        request: bool,
        withdrawn: bool,
        id: DeliveryId,
        /// How much had been seen when it was surely still queued, if that is known.
        since: Option<usize>,
    },
    /// Whoever received this request drops it, and nobody answered it.
    LetGo {
        token: String,
    },
    /// The policy dropped a delivery it received with `Session::discard`.
    Discarded {
        agent: AgentId,
        token: String,
    },
    /// The subscription yielded a durable event.
    Received {
        runtime: usize,
        event: Arc<Event>,
    },
    /// A subscription made to look for it yielded this finish, before anything acts on it.
    Noticed {
        event: Arc<Event>,
    },
    /// Whoever began something since `begun` stops polling it, for now or for good.
    Unpolled {
        begun: usize,
    },
    /// What was not polled since that was seen at `unpolled` is polled again.
    Polled {
        unpolled: usize,
    },
    /// An inbox is reserved under a number.
    Reserved {
        runtime: usize,
        inbox: AgentId,
    },
    /// What a handle showed of its agent at some moment since `since`.
    Looked {
        agent: AgentId,
        /// Where the spawn or resume of it was seen.
        start: usize,
        since: usize,
        model_calls: u64,
        history: Vec<Arc<Message>>,
        turn: u32,
    },
    /// A test agent's `Cx` is dropped, the `last` one of it or not.
    TestAgentDropped {
        agent: AgentId,
        last: bool,
    },
    /// The subscription yielded a telemetry event.
    Telemetry {
        runtime: usize,
        event: Arc<Event>,
    },
    /// What a subscription with a queue of [`SMALL`] yielded, in order, all of it read at the end.
    Lagging {
        runtime: usize,
        events: Vec<Arc<Event>>,
    },
    /// The clients' endpoint has given out all it was sent, and its inbox is closed.
    EndpointClosed {
        runtime: usize,
    },
    /// Every subscription event has been received.
    SubscriptionEnded {
        runtime: usize,
    },
    /// The runtime has shut down and nothing can run.
    Quiet {
        runtime: usize,
        unfinished: usize,
        live: usize,
        /// It still holds its journal.
        journal: bool,
    },
    Used {
        agent: AgentId,
        /// Where the spawn or resume of it was seen.
        start: usize,
        model_calls: u64,
        input_tokens: u64,
        /// The model calls of it and its descendants.
        with_descendants: u64,
        /// What its handle says its history is.
        history: Vec<Arc<Message>>,
        turn: u32,
    },
    Phase(String),
}

impl What {
    /// The call of a tool or of middleware that ended.
    fn ended_call(&self) -> Option<u64> {
        match self {
            What::ToolEnded { call, .. } | What::LayerEnded { call, .. } => Some(*call),
            _ => None,
        }
    }

    /// By how much it changes the number of tools that are recovering a call.
    pub fn recovering(&self) -> i32 {
        match self {
            What::Recovering { .. } => 1,
            What::Recovered { .. } => -1,
            _ => 0,
        }
    }
}

/// How something someone waited for ended.
#[derive(Clone, Debug)]
pub enum Outcome<T> {
    Ok(T),
    Err(Error),
    /// Whoever waited dropped it.
    Dropped,
}

#[derive(Clone, Debug)]
pub enum Stopping {
    Cancel(AgentId),
    /// With its note, and the delivery whose work it is for if it names one.
    Interrupt(AgentId, Option<Arc<Message>>, Option<DeliveryId>),
    CloseInbox(AgentId),
    /// It gives the calls that must finish this long.
    Shutdown(Micros),
    /// The last handle on the `Harness` is dropped.
    DropHarness,
}

/// What a session shows of its agent.
#[derive(Clone, Debug)]
pub struct Live {
    pub history: Vec<Arc<Message>>,
    pub turn: u32,
    /// How many of its first messages a resume restored.
    pub restored: usize,
    /// The latest reply's stop reason and usage, and whether it ends the history.
    pub last: Option<(StopReason, Usage, bool)>,
    pub interrupted: bool,
    pub inbox_closed: bool,
}

/// One record of the simulated journal.
#[derive(Clone, Debug)]
pub struct Stored {
    pub seq: u64,
    pub at: Micros,
    pub event: Arc<Event>,
    /// Where the append that wrote it was seen.
    pub append: usize,
    pub phase: usize,
}

/// The handle of an agent, and where the spawn or resume that gave it was seen.
#[derive(Clone)]
pub struct Held {
    pub start: usize,
    pub handle: AgentHandle,
}

/// A token of each agent.
type Tokens = BTreeMap<AgentId, CancellationToken>;

pub struct Runtime {
    /// Taken by the clients when they drop it.
    pub harness: Option<Arc<Owned>>,
    /// There while something they began still uses it.
    used: Weak<Owned>,
    pub endpoint: Arc<Endpoint>,
    pub journal: Weak<SimJournal>,
    down: bool,
    /// For each cancel, where it was seen, the agent and a subscription made when it returned.
    pub cancelled: Vec<(usize, AgentId, Events)>,
}

impl Runtime {
    pub fn new(harness: Arc<Owned>, endpoint: Arc<Endpoint>, journal: Weak<SimJournal>) -> Self {
        let used = Arc::downgrade(&harness);
        Self { harness: Some(harness), used, endpoint, journal, down: false, cancelled: Vec::new() }
    }
}

/// A `Harness`, and a note of when it is dropped.
pub struct Owned {
    harness: Option<Harness>,
    world: Arc<World>,
    runtime: usize,
    /// It is dropped where the executor cannot spawn.
    pub outside: AtomicBool,
}

impl Owned {
    pub fn new(harness: Harness, world: Arc<World>, runtime: usize) -> Arc<Self> {
        let outside = AtomicBool::new(false);
        Arc::new(Self { harness: Some(harness), world, runtime, outside })
    }
}

impl std::ops::Deref for Owned {
    type Target = Harness;
    fn deref(&self) -> &Harness {
        self.harness.as_ref().expect("held until it is dropped")
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let what = What::Stopping { runtime: self.runtime, stop: Stopping::DropHarness };
        let stop = self.world.saw(what);
        let sim = self.world.sim();
        let harness = self.harness.take();
        let dropped = AssertUnwindSafe(|| match self.outside.load(Ordering::SeqCst) {
            true => sim.outside(|| sim.hot(|| drop(harness))),
            false => sim.hot(|| drop(harness)),
        });
        // A waker or destructor of the simulator's own may panic in it, and this may run in one.
        let _ = std::panic::catch_unwind(dropped);
        self.world.saw(What::Stopped { stop, ok: true });
    }
}

/// Notes when all that was declared after it in its scope is gone, if a drop of it was seen to
/// begin.
pub struct Gone<'a> {
    world: &'a World,
    /// Where that was seen, or `usize::MAX`.
    dropped: AtomicUsize,
}

impl<'a> Gone<'a> {
    pub fn new(world: &'a World) -> Self {
        Self { world, dropped: AtomicUsize::new(usize::MAX) }
    }

    /// Notes `what`, the drop of something that is about to go.
    pub fn begins(&self, what: What) {
        self.dropped.store(self.world.saw(what), Ordering::Relaxed);
    }
}

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        let dropped = *self.dropped.get_mut();
        if dropped != usize::MAX {
            self.world.saw(What::Gone { dropped });
        }
    }
}

#[derive(Default)]
pub struct State {
    sim: Option<Sim>,
    pub phase: usize,
    pub runtimes: Vec<Runtime>,
    pub seen: Vec<Seen>,
    pub records: Vec<Stored>,
    next_seq: u64,
    counts: BTreeMap<String, u32>,
    /// Every operation that could go wrong, in order.
    pub operations: Vec<String>,
    pub fired: BTreeMap<String, Fault>,
    /// Faults happen.
    pub faulty: bool,
    pub names: BTreeMap<AgentId, String>,
    /// The latest agent of each entry of the plan.
    pub latest: Vec<Option<AgentId>>,
    started: u32,
    in_flight: BTreeMap<usize, Vec<Arc<Event>>>,
    /// Futures an [`Fault::Abandoned`] can drop, latest last.
    waits: Vec<(u64, AbortHandle)>,
    pub handles: Vec<Held>,
    /// The inboxes reserved under a number; see [`Act::Spawn`](crate::plan::Act::Spawn).
    pub slots: BTreeMap<usize, Arc<InboxReservation>>,
    /// Those told when the call of a tool or of middleware with that number ends.
    watched: Vec<(u64, oneshot::Sender<()>)>,
    /// The deliveries accepted for each agent, and the token each holds, as their senders know.
    pub accepted: BTreeMap<AgentId, Vec<(DeliveryId, String)>>,
    /// A token of each agent that runs.
    pub tokens: Tokens,
    /// Where the policy of each agent was last seen to start.
    pub runs: BTreeMap<AgentId, usize>,
    numbers: u64,
    acts: u32,
}

pub struct World {
    pub plan: Plan,
    state: Mutex<State>,
}

/// Whether `error`, that of an interrupt, says that it was not made, rather than how its agent
/// ended.
fn is_refusal(error: &Error) -> bool {
    match error {
        Error::Unreachable(_) => true,
        Error::Failed(why) => why.contains("interrupt") || why.contains("never held this delivery"),
        _ => false,
    }
}

impl World {
    pub fn new(plan: Plan) -> Arc<Self> {
        let latest = vec![None; plan.agents.len()];
        let state = State { latest, faulty: true, ..State::default() };
        Arc::new(Self { plan, state: Mutex::new(state) })
    }

    /// Reads or changes the state, with no scheduling point meanwhile.
    pub fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        quiet(|| f(&mut self.lock()))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn sim(&self) -> Sim {
        self.with(|w| w.sim.clone().expect("a phase is running"))
    }

    /// Starts the process again on `sim`.
    pub fn begin(&self, sim: Sim, phase: usize) {
        // What the last start left does nothing when it is dropped before this one begins.
        let waits = self.with(|w| std::mem::take(&mut w.waits));
        drop(waits);
        self.with(|w| {
            w.sim = Some(sim);
            w.phase = phase;
            w.in_flight.clear();
            w.tokens.clear();
            for runtime in &mut w.runtimes {
                runtime.down = false;
            }
        });
    }

    /// Notes `what`, unless the process has stopped, and returns where.
    pub fn saw(&self, what: What) -> usize {
        self.with(|w| w.saw(what))
    }

    pub fn note(&self, note: impl FnOnce() -> String) {
        quiet(|| self.saw(What::Note(note())));
    }

    pub fn number(&self) -> u64 {
        self.with(|w| w.number())
    }

    /// Counts one more act. Whether it may be done: a middleware that sends its agent a message at
    /// each context update keeps the agent going for as long as it does.
    pub fn may_act(&self) -> bool {
        self.with(|w| {
            w.acts += 1;
            w.acts <= MOST_ACTS
        })
    }

    pub fn name(&self, id: AgentId) -> String {
        self.with(|w| w.name(id))
    }

    /// How much has been seen.
    pub fn so_far(&self) -> usize {
        self.with(|w| w.seen.len())
    }

    /// Where the policy of the running agent `id` was seen to start.
    pub fn run_of(&self, id: AgentId) -> usize {
        self.with(|w| w.runs.get(&id).copied().unwrap_or_default())
    }

    /// Completes once the call `call` of a tool or of middleware is seen to have ended.
    pub fn call_ended(&self, call: u64) -> impl Future<Output = ()> + use<> {
        let ended = self.with(|w| {
            let ended = w.seen.iter().any(|seen| seen.what.ended_call() == Some(call));
            (!ended).then(|| {
                let (tell, told) = oneshot::channel();
                w.watched.push((call, tell));
                told
            })
        });
        async move {
            if let Some(ended) = ended {
                let _ = ended.await;
            }
        }
    }

    /// The agent named `name`.
    pub fn id(&self, name: &str) -> Option<AgentId> {
        self.with(|w| w.names.iter().find(|(_, n)| *n == name).map(|(id, _)| *id))
    }

    /// The name for one more agent of entry `agent` of the plan, or `None` if there are enough.
    pub fn new_agent(&self, agent: usize) -> Option<String> {
        self.with(|w| {
            if w.started >= MOST_AGENTS {
                return None;
            }
            w.started += 1;
            Some(match w.count(&format!("agent {agent}")) {
                0 => format!("a{agent}"),
                n => format!("a{agent}.{n}"),
            })
        })
    }

    pub async fn wait(&self, micros: Micros) {
        if micros > 0 {
            self.sim().wait(micros).await;
        }
    }

    /// Runs `future` unless it takes longer than `patience` or a fault drops it, and `None` then.
    pub async fn until<T>(
        &self,
        patience: Option<Micros>,
        future: impl Future<Output = T>,
    ) -> Option<T> {
        let (abort, registration) = AbortHandle::new_pair();
        let number = self.with(|w| {
            let number = w.number();
            w.waits.push((number, abort));
            number
        });
        let future = Box::pin(Abortable::new(future, registration));
        let output = match patience {
            None => future.await.ok(),
            Some(patience) => {
                let timer = Box::pin(self.sim().wait(patience));
                match futures::future::select(future, timer).await {
                    Either::Left((output, _)) => output.ok(),
                    Either::Right(((), _)) => None,
                }
            }
        };
        // It may hold a waker, whose drop may do anything.
        let wait = self.with(|w| {
            let at = w.waits.iter().position(|(n, _)| *n == number)?;
            Some(w.waits.remove(at))
        });
        drop(wait);
        output
    }

    /// Starts an operation of `agent`, named `who`, and returns what is wrong with it. What
    /// happens at its start has happened.
    pub async fn start(
        self: &Arc<Self>,
        io: Io,
        runtime: usize,
        who: &str,
        agent: Option<AgentId>,
    ) -> Option<Fault> {
        let fault = self.with(|w| {
            if !w.faulty {
                return None;
            }
            let kind = format!("{} {who}", io.name());
            let key = format!("{kind} {}", w.count(&kind));
            let fault = fault_at(&self.plan.faults, io, &key);
            w.operations.push(key.clone());
            if let Some(fault) = fault {
                w.fired.insert(key.clone(), fault);
            }
            w.saw(What::Io { key, fault });
            fault
        });
        match fault {
            Some(Fault::Slow(before, _)) => self.wait(before).await,
            Some(Fault::Crash(_)) if io != Io::Append => self.crash(),
            Some(cut) => self.cut(cut, At::Start, runtime, agent).await,
            None => {}
        }
        fault
    }

    /// What happens at the end of an operation that `start` returned `fault` for.
    pub async fn end(
        self: &Arc<Self>,
        fault: Option<Fault>,
        runtime: usize,
        agent: Option<AgentId>,
    ) {
        match fault {
            Some(Fault::Slow(_, after)) => self.wait(after).await,
            Some(cut) => self.cut(cut, At::End, runtime, agent).await,
            None => {}
        }
    }

    async fn cut(self: &Arc<Self>, fault: Fault, now: At, runtime: usize, agent: Option<AgentId>) {
        match (fault, agent) {
            (Fault::Cancel(at), Some(agent)) if at == now => self.cancel(runtime, agent),
            (Fault::Interrupt(at), Some(agent)) if at == now => {
                self.interrupt(runtime, agent, Note::Text, None)
            }
            (Fault::Shutdown(at), _) if at == now => {
                let world = self.clone();
                self.sim().spawn_task(async move { world.shutdown(runtime, 0).await });
            }
            (Fault::Abandoned(at), _) if at == now => {
                let wait = self.with(|w| w.waits.pop());
                if let Some((_, abort)) = wait {
                    // The future's waker may panic.
                    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| abort.abort()));
                }
            }
            _ => return,
        }
        // Long enough for it to be noticed.
        self.wait(10).await;
    }

    /// The process dies. An append under way may have kept its events.
    pub fn crash(&self) {
        self.with(|w| {
            for (append, events) in std::mem::take(&mut w.in_flight) {
                let random = hash(&[self.plan.schedule.seed, append as u64]);
                let kept = if random.is_multiple_of(2) { events.len() } else { 0 };
                w.keep(append, &events[..kept]);
            }
            w.saw(What::Note("the process dies".into()));
        });
        self.sim().crash();
    }

    fn endpoint(&self, runtime: usize) -> Arc<Endpoint> {
        self.with(|w| w.runtimes[runtime].endpoint.clone())
    }

    pub fn cancel(self: &Arc<Self>, runtime: usize, agent: AgentId) {
        let endpoint = self.endpoint(runtime);
        let (stop, ok) = self.stop(runtime, Stopping::Cancel(agent), || endpoint.cancel(agent));
        if !ok {
            return;
        }
        if let Some(harness) = self.harness(runtime) {
            let events = quiet(|| harness.subscribe(ROOM));
            self.with(|w| w.runtimes[runtime].cancelled.push((stop, agent, events)));
        }
        let tokens = self.with(|w| w.tokens.clone());
        let left = self.uncancelled(stop, false, tokens);
        if !left.is_empty() {
            let world = self.clone();
            self.sim().spawn_task(async move {
                world.sim().settled().await;
                world.uncancelled(stop, true, left);
            });
        }
    }

    /// Notes and returns those of `tokens` that are not cancelled.
    fn uncancelled(&self, stop: usize, settled: bool, mut tokens: Tokens) -> Tokens {
        tokens.retain(|_, token| !token.is_cancelled());
        let agents = tokens.keys().copied().collect();
        self.saw(What::Uncancelled { stop, settled, agents });
        tokens
    }

    /// Whether `agent` is listed as waiting for input, if it is listed.
    fn waits(&self, runtime: usize, agent: AgentId) -> Option<bool> {
        let harness = self.harness(runtime)?;
        let live = quiet(|| harness.live_agents());
        live.iter().find(|live| live.id == agent).map(|live| live.waiting_for_input)
    }

    pub fn interrupt(
        self: &Arc<Self>,
        runtime: usize,
        agent: AgentId,
        note: Note,
        delivery: Option<DeliveryId>,
    ) {
        let endpoint = self.endpoint(runtime);
        let note = self.content(note);
        let message =
            note.clone().map(|note| Arc::new(Message::new(harness_core::Role::User, note)));
        let stop = Stopping::Interrupt(agent, message, delivery);
        let before = self.waits(runtime, agent);
        let mut made = None;
        let interrupt = || {
            let mut interrupt = match delivery {
                None => endpoint.interrupt(agent, note),
                Some(delivery) => endpoint.interrupt_delivery(agent, delivery, note),
            };
            match (&mut interrupt).now_or_never() {
                Some(Err(refused)) if is_refusal(&refused) => return Err(refused),
                Some(became) => made = Some(Either::Left(became)),
                None => made = Some(Either::Right(interrupt)),
            }
            Ok(())
        };
        let (stop, _) = self.stop(runtime, stop, interrupt);
        match made {
            Some(Either::Left(result)) => {
                self.saw(What::BecameOf { stop, result });
            }
            Some(Either::Right(interrupt)) => self.await_interrupt(stop, interrupt),
            None => {}
        }
        let after = self.waits(runtime, agent);
        let waiting = before.zip(after).map(|(before, after)| before || after);
        let listed = self.harness(runtime).map(|_| after.is_some());
        self.saw(What::Interrupted { stop, listed, waiting });
    }

    fn await_interrupt(self: &Arc<Self>, stop: usize, interrupt: Interrupting) {
        let world = self.clone();
        self.sim().spawn_task(async move {
            let result = world.sim().hot_async(interrupt).await;
            world.saw(What::BecameOf { stop, result });
        });
    }

    /// Runs `f`, which does `stop`, noting when it starts and ends, and returns where it was seen
    /// and what `f` did.
    pub fn stop(
        &self,
        runtime: usize,
        stop: Stopping,
        f: impl FnOnce() -> Result<(), Error>,
    ) -> (usize, bool) {
        let stop = self.saw(What::Stopping { runtime, stop });
        let stopped = self.sim().hot(f);
        self.saw(What::Stopped { stop, ok: stopped.is_ok() });
        self.refused("stop", &stopped);
        (stop, stopped.is_ok())
    }

    /// Notes the error of `result`, that of `call`.
    pub fn refused<T>(&self, call: &'static str, result: &Result<T, Error>) {
        if let Err(error) = result {
            self.saw(What::Refused { call, error: error.clone() });
        }
    }

    /// Shut `runtime` down, giving the calls that must finish `grace`.
    pub async fn shutdown(self: &Arc<Self>, runtime: usize, grace: Micros) {
        if let Some(harness) = self.harness(runtime) {
            self.shut_down(runtime, grace, harness).await;
        }
    }

    /// Shut down a harness that the clients dropped and something they began still uses.
    pub async fn shutdown_used(self: &Arc<Self>, runtime: usize) {
        if let Some(harness) = self.with(|w| w.runtimes[runtime].used.upgrade()) {
            self.shut_down(runtime, 0, harness).await;
        }
    }

    async fn shut_down(self: &Arc<Self>, runtime: usize, grace: Micros, harness: Arc<Owned>) {
        let stop = self.saw(What::Stopping { runtime, stop: Stopping::Shutdown(grace) });
        let shutdown = async {
            match grace {
                0 => harness.shutdown().await,
                _ => harness.shutdown_with_grace(Duration::from_micros(grace)).await,
            }
        };
        // A waker or a destructor of the simulator's own may panic in it.
        let _ = AssertUnwindSafe(self.sim().hot_async(shutdown)).catch_unwind().await;
        self.saw(What::Stopped { stop, ok: true });
    }

    pub fn harness(&self, runtime: usize) -> Option<Arc<Owned>> {
        self.with(|w| w.runtimes[runtime].harness.clone())
    }

    fn content(&self, note: Note) -> Option<Content> {
        quiet(|| match note {
            Note::None => None,
            Note::Text => Some(text_content(format!("note {}", self.number()))),
            Note::TooDeep => Some(agent::deep_message().content),
            Note::Call => {
                let id = format!("note {}", self.number());
                let input = serde_json::json!({});
                Some(vec![ToolUse { id, name: "act".into(), input }.into()])
            }
        })
    }

    /// The trace: a line for everything seen.
    pub fn trace(&self) -> String {
        let w = self.lock();
        let mut trace = String::new();
        // Telemetry repeats what the lines before it say.
        let shown = |seen: &Seen| match &seen.what {
            What::Telemetry { event, .. } => matches!(**event, Event::DeliveryDropped(_)),
            What::Streamed { .. } | What::Lagging { .. } => false,
            _ => true,
        };
        for (i, seen) in w.seen.iter().enumerate().filter(|(_, seen)| shown(seen)) {
            let line = seen.what.line(&w);
            let _ = writeln!(trace, "{i:>4} {:>7}µs  {line}", seen.at);
        }
        w.with_names(trace)
    }
}

fn fault_at(faults: &Faults, io: Io, key: &str) -> Option<Fault> {
    let (seed, rates) = match faults {
        Faults::Listed(faults) => return faults.get(key).copied(),
        Faults::Drawn { seed, rates } => (*seed, rates),
    };
    let draw = |of: u64| hash(&[seed, hash_str(key), of]);
    let pick = |faults: &[Fault]| faults[draw(9) as usize % faults.len()];
    let cuts = io.cuts();
    let (crashes, stops): (Vec<_>, Vec<_>) =
        cuts.into_iter().partition(|cut| matches!(cut, Fault::Crash(_)));
    if chance(draw(0), rates.failure(io)) {
        Some(pick(&io.failures()))
    } else if chance(draw(1), rates.crash) {
        Some(pick(&crashes))
    } else if chance(draw(2), rates.stop) {
        Some(pick(&stops))
    } else {
        None
    }
}

impl State {
    pub fn saw(&mut self, what: What) -> usize {
        let Some(sim) = &self.sim else { return 0 };
        if !sim.ended() {
            if let Some(call) = what.ended_call() {
                for (_, tell) in self.watched.extract_if(.., |(of, _)| *of == call) {
                    let _ = tell.send(());
                }
            }
            self.seen.push(Seen { at: sim.now(), phase: self.phase, what });
        }
        self.seen.len().saturating_sub(1)
    }

    /// The number of times this was called with `kind` before.
    fn count(&mut self, kind: &str) -> u32 {
        let count = self.counts.entry(kind.into()).or_default();
        *count += 1;
        *count - 1
    }

    /// How many model calls `agent` has made, counting this one from 0.
    pub fn model_call(&mut self, agent: &str) -> usize {
        self.count(&format!("model call {agent}")) as usize
    }

    pub fn number(&mut self) -> u64 {
        self.numbers += 1;
        self.numbers
    }

    pub fn name(&self, id: AgentId) -> String {
        let known = self.names.get(&id).cloned();
        known.unwrap_or_else(|| "nobody".into())
    }

    /// The token that the delivery `id` holds, if its sender knows its id.
    pub fn token(&self, id: DeliveryId) -> &str {
        let mut sent = self.accepted.values().flatten();
        sent.find(|(sent, _)| *sent == id).map_or("what nobody sent", |(_, token)| token)
    }

    /// `text` with every id replaced by its name.
    pub fn with_names(&self, mut text: String) -> String {
        for (id, name) in &self.names {
            let id = id.to_string();
            if text.contains(&id) {
                text = text.replace(&id, name);
            }
        }
        text
    }

    pub fn is_down(&self, runtime: usize) -> bool {
        self.runtimes[runtime].down
    }

    pub fn take_down(&mut self, runtime: usize) {
        self.runtimes[runtime].down = true;
    }

    pub fn begin_append(&mut self, runtime: usize, events: &[Arc<Event>]) -> usize {
        let agent = events[0].agent().expect("a journaled event belongs to an agent");
        for event in events {
            if let Event::AgentSpawned(spawned) = &**event
                && let Some((name, _)) = spawned.name.as_deref().and_then(agent::start_of)
            {
                self.names.insert(agent, name.into());
                let entry = name.trim_start_matches('a').split('.').next().unwrap_or_default();
                if let Ok(entry) = entry.parse::<usize>()
                    && !spawned.resumed
                {
                    self.latest[entry] = Some(agent);
                }
            }
        }
        let append = self.saw(What::Append { runtime, agent, events: events.to_vec() });
        self.in_flight.insert(append, events.to_vec());
        append
    }

    /// Puts `events`, the first of those of the append seen at `append`, in the journal.
    pub fn keep(&mut self, append: usize, events: &[Arc<Event>]) {
        self.in_flight.remove(&append);
        let Some(sim) = &self.sim else { return };
        if sim.ended() {
            return;
        }
        let at = sim.now();
        for event in events {
            self.next_seq += 1;
            let (seq, event, phase) = (self.next_seq, event.clone(), self.phase);
            self.records.push(Stored { seq, at, event, append, phase });
        }
        self.saw(What::Kept { append, kept: events.len() });
    }

    /// Reads the journal back as a new process does, from its JSON.
    pub fn reload(&mut self) {
        for record in &mut self.records {
            let json = serde_json::to_string(&*record.event).expect("an event is JSON");
            record.event = Arc::new(serde_json::from_str(&json).expect("an event reads back"));
        }
    }

    /// Whether the journal holds `agent` as one spawned without a parent.
    pub fn is_root(&self, agent: AgentId) -> bool {
        self.records.iter().find_map(|record| match &*record.event {
            Event::AgentSpawned(spawned) if spawned.agent == agent => {
                Some(spawned.lineage.parent().is_none())
            }
            _ => None,
        }) == Some(true)
    }

    /// Every agent whose last run has work left, in the order of their first records.
    pub fn agents_with_work_left(&self) -> Vec<AgentId> {
        let of = |agent| self.records.iter().filter(move |r| r.event.agent() == Some(agent));
        self.agents().into_iter().filter(|agent| has_work_left(of(*agent))).collect()
    }

    pub fn agents(&self) -> Vec<AgentId> {
        let mut seen = BTreeSet::new();
        self.records.iter().filter_map(|r| r.event.agent()).filter(|a| seen.insert(*a)).collect()
    }
}

/// Whether the last run that `records`, one agent's, tell of is open, or ended as it was stopped or
/// lost to the journal.
pub fn has_work_left<'a>(records: impl IntoIterator<Item = &'a Stored>) -> bool {
    records.into_iter().fold(None, |left, record| match &*record.event {
        Event::AgentSpawned(_) => Some(true),
        Event::AgentFinished(finished) => left.map(|_| {
            finished.message.is_none()
                && (finished.cancel_cause.is_some()
                    || finished.error_kind == Some(ErrorKind::Journal))
        }),
        _ => left,
    }) == Some(true)
}

/// `history` in short: a letter for each message's role, with its text or its tool ids.
fn brief(history: &[Arc<Message>]) -> String {
    history.iter().map(|m| message(m)).collect::<Vec<_>>().join(" ")
}

pub fn message(message: &Message) -> String {
    let mut parts = Vec::new();
    for block in &message.content {
        if let Some(call) = block.as_tool_use() {
            parts.push(format!("call {}", call.id));
        } else if let Some(result) = block.as_tool_result() {
            let text = harness_core::render_text(&result.content);
            let text: String = text.chars().take(40).collect();
            parts.push(format!("result {}={text:?}", result.id));
        } else if let Some(text) = block.as_text() {
            parts.push(format!("{:?}", text.text));
        } else if let Block::Thinking(Thinking { signature: Some(signed), .. })
        | Block::RedactedThinking(RedactedThinking { data: signed, .. }) = block
        {
            parts.push(format!("reasoning {}", &signed[..signed.len().min(4)]));
        }
    }
    format!("{:?}[{}]", message.role, parts.join(", ")).to_lowercase()
}

pub fn event(event: &Event) -> String {
    match event {
        Event::AgentSpawned(s) => {
            let kind = if s.resumed { "Spawned(resumed)" } else { "Spawned" };
            format!("{kind} {}", s.policy)
        }
        Event::ContextCheckpoint(c) => format!("Checkpoint {}", brief(&c.messages)),
        Event::AgentFinished(f) => match &f.error {
            Some(error) => format!("Finished {:?}, cause {:?}", error, f.cancel_cause),
            None => format!("Finished ok, cause {:?}", f.cancel_cause),
        },
        Event::MessageAppended(m) => match &m.stop {
            Some(stop) => format!("Reply({stop}) {}", message(&m.message)),
            None => format!("Message {}", message(&m.message)),
        },
        other => other.tag().to_string(),
    }
}

impl<T> Outcome<T> {
    fn line(&self, ok: impl FnOnce(&T) -> String) -> String {
        match self {
            Outcome::Ok(value) => ok(value),
            Outcome::Err(error) => format!("error: {error}"),
            Outcome::Dropped => "dropped by its caller".into(),
        }
    }
}

impl What {
    fn line(&self, w: &State) -> String {
        let name = |id: &AgentId| w.name(*id);
        let events =
            |events: &[Arc<Event>]| events.iter().map(|e| event(e)).collect::<Vec<_>>().join("; ");
        match self {
            What::Note(note) => note.clone(),
            What::Io { key, fault: None } => format!("io      {key}"),
            What::Io { key, fault: Some(fault) } => format!("io      {key}   FAULT {fault:?}"),
            What::Append { runtime, agent, events: appended } => {
                format!("append  {} (runtime {runtime}): {}", name(agent), events(appended))
            }
            What::Kept { append, kept } => format!("kept    {kept} of append #{append}"),
            What::Appended { append, ok } => {
                format!("append #{append} {}", if *ok { "acknowledged" } else { "failed" })
            }
            What::PolicyStarted { agent, state, .. } => {
                format!("policy  {} starts with {}", name(agent), brief(&state.history))
            }
            What::PolicyEnded { agent, result, cause, panicked, .. } => {
                let result = match result {
                    _ if *panicked => "panicked".into(),
                    Ok(answer) => message(answer),
                    Err(error) => format!("error: {error}"),
                };
                format!("policy  {} returns {result}, cause {cause:?}", name(agent))
            }
            What::Session { agent, call, .. } => format!("session {} {call}", name(agent)),
            What::SessionEnded { agent, call, error, .. } => match error {
                Some(error) => format!("session {} {call} failed: {error}", name(agent)),
                None => format!("session {} {call} returned", name(agent)),
            },
            What::Gone { dropped } => format!("dropped #{dropped} is gone"),
            What::SessionDropped { agent, call, .. } => {
                format!("session {} {call} dropped by the policy", name(agent))
            }
            What::ContextUpdate { agent } => format!("context {} updates", name(agent)),
            What::LayerStarted { agent, call } => {
                format!("layer   {} call {call}", name(agent))
            }
            What::RefusedReasoning { agent, why } => {
                format!("model   {} refuses: {why}", name(agent))
            }
            What::StreamFailed { agent } => format!("stream  {} yields an error", name(agent)),
            What::Streamed { agent, text } => format!("stream  {}: {text:?}", name(agent)),
            What::Invoked { agent, result, .. } => {
                format!("invoke  by {}: {result:?}", name(agent))
            }
            What::Refused { call, error } => format!("refused {call}: {error}"),
            What::Emitted { agent, error, .. } => match error {
                Some(error) => format!("emit    by {} failed: {error}", name(agent)),
                None => format!("emit    by {}", name(agent)),
            },
            What::Interrupted { stop, waiting, .. } => {
                format!("interrupt #{stop} found the agent waiting: {waiting:?}")
            }
            What::BecameOf { stop, result } => format!("interrupt #{stop} became {result:?}"),
            What::Uncancelled { stop, settled, agents } => {
                let agents: Vec<_> = agents.iter().map(name).collect();
                let when = if *settled { "leaves" } else { "left" };
                format!("cancel #{stop} {when} running: {agents:?}")
            }
            What::StartedAfter { stop, agent, tool_uses } => {
                format!("after cancel #{stop}, {} started {tool_uses:?}", name(agent))
            }
            What::Joined { agent, result, .. } => match result {
                Ok(answer) => format!("joined  {}: {}", name(agent), message(answer)),
                Err(error) => format!("joined  {}: error: {error}", name(agent)),
            },
            What::Unjoined { agent } => format!("join    of {} would not return", name(agent)),
            What::Telemetry { event: received, .. } => {
                format!(
                    "event   {}: {}",
                    received.agent().map_or(String::new(), |a| name(&a)),
                    event(received)
                )
            }
            What::Noticed { event, .. } => {
                let agent = event.agent().map_or(String::new(), |a| name(&a));
                format!("notice  {agent}: its finish")
            }
            What::Unpolled { begun } => format!("what began since #{begun} is not polled"),
            What::Polled { unpolled } => format!("what #{unpolled} says is polled again"),
            What::Reserved { runtime, inbox } => {
                format!("reserve {} in runtime {runtime}", name(inbox))
            }
            What::Looked { agent, history, turn, .. } => {
                format!("look    {} is at turn {turn} with {}", name(agent), brief(history))
            }
            What::TestAgentDropped { agent, last } => {
                format!("the test agent {} is dropped, the last of it: {last}", name(agent))
            }
            What::Discarded { agent, token } => format!("discard {token} by {}", name(agent)),
            What::Lagging { runtime, events } => {
                format!("a small subscription of runtime {runtime} yielded {} events", events.len())
            }
            What::Offering { agent, tools } => format!("{} offers {tools:?}", name(agent)),
            What::ModelCall { agent, messages, .. } => {
                format!("model   {} called with {}", name(agent), brief(messages))
            }
            What::ToolStarted { agent, call, tool_use, invoked, must_finish, .. } => {
                let how = if *invoked { "invoked" } else { "called" };
                let must = if *must_finish { ", which must finish" } else { "" };
                format!("tool    {} {how}, tool use {tool_use:?}, call {call}{must}", name(agent))
            }
            What::LayerEnded { call, returned } => {
                format!("layer   call {call} {}", if *returned { "returned" } else { "dropped" })
            }
            What::ToolEnded { agent, call, result, stopped } => {
                let stopped = if *stopped { ", its token cancelled" } else { "" };
                format!("tool    {} call {call} ended: {result:?}{stopped}", name(agent))
            }
            What::Token { agent, call, cancelled } => {
                let is = if *cancelled { "is" } else { "is NOT" };
                format!("tool    {} call {call}'s token {is} cancelled", name(agent))
            }
            What::Awaiting { agent, own, wait, .. } => {
                let who = if *own { "policy" } else { "call" };
                format!("await   {wait}: a {who} of {} waits for a delivery", name(agent))
            }
            What::Awaited { wait, result, .. } => {
                format!("await   {wait} ended: {}", result.line(|()| "ok".into()))
            }
            What::Sleeping { sleep, micros } => format!("sleep   {sleep} for {micros}µs"),
            What::Slept { sleep, over } => format!("sleep   {sleep} is over: {over}"),
            What::Tried { agent, took } => format!("try     {} took one: {took}", name(agent)),
            What::Parking { agent, call, park } => {
                format!("park    {park} by {} in call {call:?}", name(agent))
            }
            What::ParkBegun { park } => format!("park    {park} waits"),
            What::ParkOver { park } => format!("park    {park} has waited"),
            What::ParkEnded { park, result } => {
                format!("park    {park} ended: {}", result.line(|()| "ok".into()))
            }
            What::LetGo { token } => format!("let go  {token}, unanswered"),
            What::TookTooDeep { agent, error, .. } => {
                let error = error.as_ref().map(ToString::to_string);
                format!("a value too deep by {}: {error:?}", name(agent))
            }
            What::Recovering { agent } => format!("tool    {} recovers a call", name(agent)),
            What::Recovered { agent } => format!("tool    {} recovered a call", name(agent)),
            What::Spawning { label, parent, lifetime, call, .. } => {
                let by = parent.map_or("a client".into(), |p| name(&p));
                let call = call.map_or(String::new(), |c| format!(" in call {c}"));
                format!("spawn   {label} by {by}{call}, lifetime {lifetime:?}")
            }
            What::Counted { live, .. } => format!("a start is told that {live} agents live"),
            What::Spawned { spawn, result } => {
                format!("spawn #{spawn} returned: {}", result.line(name))
            }
            What::Resuming { runtime, agent, parent, lifetime, call, .. } => {
                let by = parent.map_or(String::new(), |p| format!(" by {}", name(&p)));
                let call = call.map_or(String::new(), |c| format!(" in call {c}"));
                format!(
                    "resume  {} in runtime {runtime}{by}{call}, lifetime {lifetime:?}",
                    name(agent)
                )
            }
            What::Resumed { resume, result } => {
                format!("resume #{resume} returned: {}", result.line(|()| "ok".into()))
            }
            What::CallAgent { agent, call, key, id, .. } => {
                let call = call.map_or(String::new(), |c| format!(" in call {c}"));
                format!("run     {id}, sub-agent {key} of {}{call}", name(agent))
            }
            What::CallAgentResumed { start } => format!("resume #{start} goes on with it"),
            What::CallAgentEnded { run, result } => {
                format!("run #{run} ended: {}", result.line(|r| format!("{r:?}")))
            }
            What::Abandoning { runtime, agent } => {
                format!("abandon {} in runtime {runtime}", name(agent))
            }
            What::Abandoned { agent, result, .. } => {
                format!("abandon of {} returned: {}", name(agent), result.line(|()| "ok".into()))
            }
            What::Reachable { agent, reached } => {
                format!("agent   {} reachable: {reached}", name(agent))
            }
            What::Stopping { runtime, stop } => match stop {
                Stopping::Cancel(agent) => format!("cancel  {}", name(agent)),
                Stopping::Interrupt(agent, note, delivery) => {
                    let note = note.as_ref().map(|n| message(n));
                    let of = delivery.map_or(String::new(), |d| format!(" serving {}", w.token(d)));
                    format!("interrupt {}{of} with note {note:?}", name(agent))
                }
                Stopping::CloseInbox(agent) => format!("close the inbox of {}", name(agent)),
                Stopping::Shutdown(0) => format!("shutdown of runtime {runtime}"),
                Stopping::Shutdown(grace) => {
                    format!("shutdown of runtime {runtime}, with a grace of {grace}µs")
                }
                Stopping::DropHarness => format!("runtime {runtime} is dropped"),
            },
            What::Stopped { stop, ok } => {
                format!("stop #{stop} returned{}", if *ok { "" } else { ": unreachable" })
            }
            What::Sending { token, to, from, .. } => {
                format!("send    {token} from {} to {}", name(from), name(to))
            }
            What::Sent { token, id: Some(_) } => format!("send    {token} accepted"),
            What::Sent { token, id: None } => format!("send    {token} refused"),
            What::Requesting { token, to, from, .. } => {
                format!("request {token} from {} to {}", name(from), name(to))
            }
            What::Answered { token, result } => {
                format!("request {token} ended: {}", result.line(Clone::clone))
            }
            What::Replied { token, ok } => {
                format!("reply to {token} {}", if *ok { "accepted" } else { "refused" })
            }
            What::Recording { agent, number } => {
                format!("record  mark {number} by {} is asked for", name(agent))
            }
            What::Recorded { agent, ok: true, .. } => format!("record  by {}", name(agent)),
            What::Recorded { agent, .. } => format!("record  by {} failed", name(agent)),
            What::Took { agent, token, .. } => format!("took    {token} by {}", name(agent)),
            What::Received { event: received, .. } => {
                let agent = received.agent().map_or(String::new(), |a| name(&a));
                format!("event   {agent}: {}", event(received))
            }
            What::EndpointClosed { runtime } => {
                format!("the clients' endpoint of runtime {runtime} closed")
            }
            What::SubscriptionEnded { runtime } => {
                format!("the subscription of runtime {runtime} ended")
            }
            What::Quiet { runtime, unfinished, live, .. } => format!(
                "runtime {runtime} is quiet: {unfinished} tasks unfinished, {live} agents listed"
            ),
            What::Used { agent, model_calls, .. } => {
                format!("usage   {}: {model_calls} model calls", name(agent))
            }
            What::Phase(phase) => format!("──── {phase}"),
        }
    }
}
