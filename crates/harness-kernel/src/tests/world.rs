//! A driver's side of the kernel, which checks every step against the design. It judges what goes
//! in and what comes out, and asks the kernel only what the driver also reads.

use std::collections::BTreeMap;

use super::history::first_fault_read;
use super::history::may_follow;
use super::history::view;
use crate::*;

macro_rules! ensure {
    ($cond:expr, $($why:tt)*) => {
        if !$cond {
            return Err(format!($($why)*));
        }
    };
}

pub type Check = Result<(), String>;

/// What a ticket was for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Want {
    /// With this seed.
    Start(Vec<Message>),
    Op(Request),
    Record,
    Park(u64),
    Unpark(u64),
    Receive(Receive),
    Interrupt,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Asked {
    pub want: Want,
    /// Its chain or its dispatch was running when the agent was stopped, or it is a start asked
    /// for after that.
    stopped: bool,
    /// Its chain or its dispatch was running when the work was interrupted.
    interrupted: bool,
    /// An interrupt that waits although nothing can report it any more, as its report was asked
    /// for before.
    reporting: bool,
    /// The interrupts journaled when it was asked.
    reports: usize,
    /// The messages of the history when it was asked, for an operation that appends.
    entries: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Running {
    pub dispatch: u64,
    pub call: u64,
    pub aborted: bool,
    /// It parked, or an earlier run left it parked, and it has not gone on.
    pub parked: bool,
    /// It parked in this run, and has not gone on.
    waiting: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct World {
    pub state: State,
    pub keep: bool,
    pub ticket: u64,
    pub asked: BTreeMap<u64, Asked>,
    /// The agent's durable entries.
    pub journal: Vec<Entry>,
    /// Entries this run found in it.
    found: usize,
    pub writing: Option<Vec<Item>>,
    pub failed: bool,
    finishing: bool,
    pub over: bool,
    pub stop: Option<Cause>,
    /// Chains running, and whether each was aborted.
    pub chains: BTreeMap<u64, bool>,
    pub calls: Vec<Running>,
    /// Calls that returned a result not yet durable.
    owed: Vec<(u64, u64)>,
    pub recovering: Vec<u64>,
    /// The write of a resume is durable.
    claimed: bool,
    /// The journal refused the spawn.
    refused: bool,
    pub resumed: bool,
    pub children: bool,
    children_closed: bool,
    pub returned: bool,
    pub delivered: u64,
    pub taken: u64,
    pub closed: bool,
    /// The interrupt of the current work, until its report is queued, which ends the work.
    pending: Option<u64>,
    /// Interrupts nobody has been told of, pending or not, while someone is left to be told.
    untold: Vec<u64>,
    /// The interrupt that cut each sample, until the sample ends.
    cuts: BTreeMap<u64, u64>,
    /// The call an interrupt cut off with text streamed, until the report of it is written.
    cut_off: Option<u64>,
    /// Samples whose model returned what is no reply.
    spoilt: Vec<u64>,
    /// Why the latest park is refused, if it is.
    refusal: Option<Error>,
    /// Interrupts of which someone was told.
    heard: Vec<u64>,
    /// The interrupt journaled last.
    reported: u64,
    /// Interrupts of deliveries not taken.
    marks: Vec<(u64, u64)>,
    /// The policy waits for input, or was told of a delivery and has not gone on.
    idle: bool,
    /// The waits told last, but for those dropped since.
    pub ready: Vec<u64>,
    /// Deliveries taken when the current work began.
    before: u64,
    /// The operation begun last, whether its model reply is durable, and whether its future was
    /// dropped.
    last: u64,
    replied: bool,
    unseen: bool,
    /// The policy learned of this step's reply, and is about to dispatch the calls it left open.
    between: Option<u64>,
    /// The calls that were open when a dispatch was dropped, the length of the journal then, and
    /// the dispatch.
    abandoned: (Vec<u64>, usize, u64),
}

impl World {
    pub fn new(keep: bool) -> Self {
        World {
            state: State::new(keep),
            keep,
            ticket: 0,
            asked: BTreeMap::new(),
            journal: Vec::new(),
            found: 0,
            writing: None,
            failed: false,
            finishing: false,
            over: false,
            stop: None,
            chains: BTreeMap::new(),
            calls: Vec::new(),
            owed: Vec::new(),
            recovering: Vec::new(),
            claimed: false,
            refused: false,
            resumed: false,
            children: false,
            children_closed: false,
            returned: false,
            delivered: 0,
            taken: 0,
            closed: false,
            pending: None,
            untold: Vec::new(),
            cuts: BTreeMap::new(),
            cut_off: None,
            spoilt: Vec::new(),
            refusal: None,
            heard: Vec::new(),
            reported: 0,
            marks: Vec::new(),
            idle: false,
            ready: Vec::new(),
            before: 0,
            last: 0,
            replied: false,
            unseen: false,
            between: None,
            abandoned: (Vec::new(), 0, 0),
        }
    }

    pub fn last_begun(&self) -> Option<u64> {
        (self.last > 0).then_some(self.last)
    }

    pub fn running(&self) -> bool {
        self.state.phase() == Phase::Running
    }

    fn reports(&self) -> usize {
        self.journal.iter().filter(|e| matches!(e, Entry::Interrupted { .. })).count()
    }

    /// Every operation asked for before `op` has ended, or is a sample as `op` is.
    fn is_next(&self, op: u64, sample: bool) -> bool {
        self.asked.range(..op).all(|(_, earlier)| match &earlier.want {
            Want::Op(request) => sample && *request == Request::Sample,
            _ => true,
        })
    }

    /// An operation whose future still waits.
    pub fn in_op(&self) -> bool {
        self.asked.values().any(|a| matches!(a.want, Want::Op(_)))
    }

    /// The policy is in an operation, or between the two of a step.
    fn works(&self) -> bool {
        self.in_op() || self.between.is_some()
    }

    /// The calls a dropped dispatch left are answered, but for a parked one that a shutdown leaves
    /// open.
    fn answered_abandoned(&self, journal: &[Entry]) -> bool {
        let (calls, at, _) = &self.abandoned;
        let since = &journal[*at..];
        calls.iter().all(|c| self.shut_parked(*c) || since.iter().any(|e| answered(e).contains(c)))
    }

    /// Dispatch `op` is dropped, by its future or by the return of the policy.
    fn abandon(&mut self, op: u64) {
        self.abandoned = (view(&self.journal).open, self.journal.len(), op);
    }

    fn shut_parked(&self, call: u64) -> bool {
        let shut = self.keep && self.stop == Some(Cause::ShutDown);
        shut && view(&self.journal).parked.contains(&call)
    }

    /// Operation `op` has begun, or ended.
    fn check_abandoned(&self, op: u64) -> Check {
        let answered = op <= self.abandoned.2 || !self.running() || self.failed;
        ensure!(
            answered || self.answered_abandoned(&self.journal),
            "{op} began before the calls of a dropped dispatch, {:?}, were answered",
            self.abandoned
        );
        Ok(())
    }

    fn waits(&self) -> bool {
        self.asked.values().any(|a| a.want == Want::Receive(Receive::Ready))
    }

    pub fn feed(&mut self, input: Input) -> Check {
        let before = self.clone();
        if ticket(&input).is_some_and(|op| op <= self.ticket) {
            let effects = step(&mut self.state, input);
            ensure!(effects == [Effect::Refused(Error::UsedTicket)], "a used ticket: {effects:?}");
            ensure!(self.state == before.state, "a used ticket changed the state");
            return Ok(());
        }
        let expected = self.expect(&input);
        let interrupts = matches!(expected.asked, Some(Asked { want: Want::Interrupt, .. }));
        let effects = step(&mut self.state, input.clone());
        if let Some(asked) = expected.asked {
            self.asked.insert(self.ticket, asked);
        }
        for effect in &effects {
            self.observe(effect)?;
        }
        if expected.nothing {
            ensure!(effects.is_empty(), "{input:?} did {effects:?}");
            ensure!(self.state == before.state, "{input:?} changed the state");
        }
        for effect in &effects {
            let Effect::Reply { op, reply } = effect else { continue };
            let asked = before.asked.get(op).map(|asked| &asked.want);
            // One that is there for the report of an interrupt is told what the waits there are.
            let left = input == Input::Returned
                && matches!(asked, Some(Want::Op(_)))
                && *reply != Err(Error::Closed);
            let dropped = left || input == Input::Drop(*op);
            ensure!(
                (*reply == Err(Error::Dropped)) == dropped,
                "{op}, dropped: {dropped}, {reply:?}"
            );
        }
        if matches!(input, Input::Deliver) {
            let told = matches!(effects[..], [Effect::Queued(_) | Effect::Refused(_), ..]);
            ensure!(told, "a delivery neither queued nor refused: {effects:?}");
        }
        if let Input::ContextEnded { op, .. } | Input::ModelEnded { op, .. } = &input
            && (self.stop.is_some() || self.failed)
        {
            let waits = before.chains.contains_key(op) && self.asked.contains_key(op);
            ensure!(!waits, "{op} ended after the agent was halted, and is not answered");
        }
        if interrupts {
            // It waits for its report, or for its delivery, if and only if it is to be reported.
            let op = self.ticket;
            let counts = self.pending == Some(op) || self.marks.iter().any(|m| m.1 == op);
            ensure!(self.asked.contains_key(&op) == counts, "it counts: {counts}, {effects:?}");
        }
        self.check_interrupts()?;
        self.end_reported();
        if matches!(input, Input::Drop(_)) {
            self.forget_untold()?;
        }
        self.rest_if_idle();
        self.check_state()?;
        self.after(&before, &effects)
    }

    /// The kernel's own invariant, and that it owes an answer to whoever waits for one.
    fn check_state(&self) -> Check {
        let sound = self.state.invariant(self.writing.as_deref());
        ensure!(sound.is_ok(), "broken: {sound:?}");
        let mut owed = self.state.owed();
        owed.sort_unstable();
        ensure!(owed.iter().eq(self.asked.keys()), "it owes {owed:?}");
        Ok(())
    }

    /// The policy does nothing but wait for input. With the inbox closed, a wait lasts only while
    /// an interrupt is journaled for it.
    fn only_waits(&self) -> bool {
        self.running() && self.waits() && !self.works() && !self.closed
    }

    /// An operation that ended while the policy also waited for input leaves it idle.
    fn rest_if_idle(&mut self) {
        if self.only_waits() {
            self.rest();
        }
    }

    fn rest(&mut self) {
        self.idle = true;
        self.before = self.taken;
        self.pending = None;
        self.untold.clear();
    }

    fn wake(&mut self) {
        self.idle = false;
        self.ready.clear();
    }

    /// The report of the pending interrupt was queued in this step, which ends the work. A stop
    /// tells: it answers at once an interrupt whose report is not queued.
    fn end_reported(&mut self) {
        let Some(op) = self.pending else { return };
        let effects = step(&mut self.state.clone(), Input::Stop(Cause::Cancelled));
        if !effects.contains(&Effect::Reply { op, reply: Ok(Outcome::Ignored) }) {
            self.pending = None;
            self.before = self.taken;
        }
    }

    /// Forget the interrupts of which nobody is left to be told: which are reported, and to nobody,
    /// if nothing but what is outstanding happens.
    fn forget_untold(&mut self) -> Check {
        if self.untold.iter().all(|op| self.pending == Some(*op)) {
            return Ok(());
        }
        let mut later = self.clone();
        later.settle(0)?;
        let left = |op: &u64| later.asked.contains_key(op) || later.heard.contains(op);
        self.untold.retain(left);
        Ok(())
    }

    /// Operation `op` learned of an interrupt: the one that cut it, or the one just journaled.
    fn told(&mut self, op: u64, asked: &Asked) -> Check {
        let interrupt = match self.cuts.remove(&op) {
            Some(cut) => {
                let durable = !self.asked.contains_key(&cut);
                ensure!(durable, "{op} was told of {cut}, which is not journaled");
                cut
            }
            None => {
                ensure!(self.reports() > asked.reports, "no interrupt journaled");
                self.reported
            }
        };
        self.untold.retain(|i| *i != interrupt);
        self.heard.push(interrupt);
        Ok(())
    }

    /// An interrupt of the current work, if none is pending.
    fn work(&mut self, interrupt: u64) {
        if self.pending.is_none() {
            self.pending = Some(interrupt);
            self.untold.push(interrupt);
            for op in self.chains.keys() {
                let sample = Want::Op(Request::Sample);
                if self.asked.get(op).is_some_and(|a| a.want == sample) {
                    self.cuts.entry(*op).or_insert(interrupt);
                }
                if let Some(asked) = self.asked.get_mut(op) {
                    asked.interrupted = true;
                }
            }
            for call in &self.calls {
                if let Some(asked) = self.asked.get_mut(&call.dispatch) {
                    asked.interrupted = true;
                }
            }
        }
    }

    fn set_parked(&mut self, dispatch: u64, call: u64, parked: bool) {
        for running in &mut self.calls {
            let same = (running.dispatch, running.call, running.aborted) == (dispatch, call, false);
            // To go on means nothing without a park.
            if same && (parked || running.waiting) {
                running.parked = parked;
                running.waiting = parked;
            }
        }
    }

    /// Once nothing can report an interrupt any more, each is answered in that step, but for one
    /// whose report the journal is to get.
    fn check_interrupts(&mut self) -> Check {
        if self.may_interrupt() {
            return Ok(());
        }
        let waiting = self.asked.values_mut().filter(|a| a.want == Want::Interrupt);
        let mut count = 0;
        for asked in waiting {
            asked.reporting = true;
            count += 1;
        }
        ensure!(count <= usize::from(!self.failed), "{count} interrupts wait for nothing");
        Ok(())
    }

    fn forget_interrupts(&mut self) {
        self.pending = None;
        self.untold.clear();
        self.marks.clear();
    }

    fn may_interrupt(&self) -> bool {
        self.stop.is_none() && !self.failed && !self.returned && !self.over
    }

    /// The run starts from `journal`. What was asked before counts from there.
    fn find(&mut self, journal: Vec<Entry>) {
        self.found = journal.len();
        self.journal = journal;
        let (reports, entries) = (self.reports(), self.found);
        for asked in self.asked.values_mut() {
            asked.reports = reports;
            asked.entries = entries;
        }
    }

    /// Note what `input` means, before the kernel sees it.
    fn expect(&mut self, input: &Input) -> Expected {
        let (reports, entries) = (self.reports(), self.journal.len());
        let early = self.stop.is_some();
        let ask = |want| {
            let (stopped, interrupted) = (early && matches!(want, Want::Start(_)), false);
            let asked =
                Some(Asked { want, stopped, interrupted, reporting: false, reports, entries });
            Expected { asked, nothing: false }
        };
        let mut nothing = false;
        match input {
            Input::Spawn { op, seed } => {
                self.ticket = *op;
                if self.state.phase() == Phase::New {
                    // An earlier resume may have been refused.
                    self.resumed = false;
                    self.find(Vec::new());
                }
                return ask(Want::Start(seed.clone()));
            }
            Input::Resume { op, journal, seed, .. } => {
                self.ticket = *op;
                if self.state.phase() == Phase::New
                    && self.stop.is_none()
                    && first_fault_read(journal).is_none()
                {
                    self.resumed = true;
                    self.find(journal.clone());
                }
                return ask(Want::Start(seed.clone()));
            }
            Input::Recovered(call) => {
                nothing = !self.recovering.contains(call);
                self.recovering.retain(|c| c != call);
            }
            Input::Begin { op, request } => {
                self.ticket = *op;
                self.wake();
                self.unseen = false;
                self.last = *op;
                self.replied = false;
                self.between = None;
                return ask(Want::Op(request.clone()));
            }
            Input::Record { op } => {
                self.ticket = *op;
                return ask(Want::Record);
            }
            Input::Park { op, dispatch, call } => {
                self.ticket = *op;
                let same = |c: &&Running| (c.dispatch, c.call) == (*dispatch, *call);
                self.refusal = match self.calls.iter().find(same) {
                    _ if !self.keep => Some(Error::NotKept),
                    Some(call) if !call.aborted => call.waiting.then_some(Error::AlreadyParked),
                    _ => Some(Error::CallOver),
                };
                if self.keep {
                    self.set_parked(*dispatch, *call, true);
                }
                return ask(Want::Park(*call));
            }
            Input::Unpark { op, dispatch, call } => {
                self.ticket = *op;
                self.set_parked(*dispatch, *call, false);
                return ask(Want::Unpark(*call));
            }
            Input::Receive { op, how } => {
                self.ticket = *op;
                if *how == Receive::Ready {
                    self.ready.clear();
                }
                // A closed inbox keeps the interrupt for whoever waits, and such a wait is at work.
                if *how == Receive::Ready
                    && self.running()
                    && self.may_interrupt()
                    && !self.works()
                    && !(self.closed && (self.pending.is_some() || self.waits()))
                {
                    self.rest();
                }
                return ask(Want::Receive(*how));
            }
            Input::Interrupt { op, note } => {
                self.ticket = *op;
                let valid = is_note(note);
                let started = self.state.phase() != Phase::New;
                let told = self.untold.is_empty();
                if valid && started && self.may_interrupt() && !self.idle && told {
                    self.work(*op);
                }
                return ask(Want::Interrupt);
            }
            Input::InterruptDelivery { op, delivery, note } => {
                self.ticket = *op;
                if is_note(note) && self.may_interrupt() {
                    if *delivery > self.taken && *delivery <= self.delivered {
                        if self.marks.iter().all(|m| m.0 != *delivery) {
                            self.marks.push((*delivery, *op));
                        }
                    } else if *delivery > self.before && *delivery <= self.taken {
                        self.work(*op);
                    }
                }
                return ask(Want::Interrupt);
            }
            Input::Drop(op) => {
                self.unseen |= self.last == *op;
                if let Some(Asked { want: Want::Op(Request::Dispatch { .. }), .. }) =
                    self.asked.get(op)
                {
                    self.abandon(*op);
                }
                self.between = self.between.filter(|step| step != op);
                self.chains.remove(op);
                self.cuts.remove(op);
                let ready = Want::Receive(Receive::Ready);
                let waited = self.asked.get(op).is_some_and(|a| a.want == ready);
                if self.idle && (waited || self.ready.contains(op)) {
                    self.ready.retain(|r| r != op);
                    let waits = self.asked.iter().any(|(o, a)| o != op && a.want == ready);
                    if !waits && self.ready.is_empty() {
                        self.wake();
                    }
                }
            }
            Input::ContextEnded { op, .. } => nothing = self.chains.remove(op).is_none(),
            Input::ModelEnded { op, reply, text } => {
                nothing = self.chains.remove(op).is_none();
                let runs = !nothing && self.stop.is_none() && !self.failed;
                if let Some(Asked { want: Want::Op(request), interrupted, .. }) = self.asked.get(op)
                    && runs
                {
                    let sample = *request == Request::Sample;
                    if !sample && *interrupted && *text {
                        self.cut_off = Some(*op);
                    }
                    let reply = reply.as_ref().map(|message| message.role);
                    if sample && reply.is_some_and(|role| role != Role::Assistant) {
                        self.spoilt.push(*op);
                    }
                }
            }
            Input::CallEnded { dispatch, call, end } => {
                let at = self.calls.iter().position(|c| (c.dispatch, c.call) == (*dispatch, *call));
                nothing = at.is_none();
                if let Some(at) = at {
                    let ended = self.calls.remove(at);
                    let shut = self.stop == Some(Cause::ShutDown) && ended.aborted && ended.parked;
                    if *end == CallEnd::Returned && !self.failed && !shut {
                        self.owed.push((*dispatch, *call));
                    }
                }
            }
            Input::Stop(cause) => {
                let ended = matches!(self.state.phase(), Phase::Closing | Phase::Over);
                nothing = self.stop.is_some() || ended;
                if !nothing {
                    self.stop = Some(*cause);
                    self.forget_interrupts();
                    let busy: Vec<u64> = self
                        .chains
                        .keys()
                        .copied()
                        .chain(self.calls.iter().map(|c| c.dispatch))
                        .collect();
                    for op in busy {
                        if let Some(asked) = self.asked.get_mut(&op) {
                            asked.stopped = true;
                        }
                    }
                }
            }
            Input::Written(written) => {
                nothing = self.writing.is_none();
                if let Some(items) = self.writing.take() {
                    if *written == Written::Durable {
                        for item in items {
                            if let Source::Returned { dispatch, call } = item.source {
                                self.owed.retain(|o| *o != (dispatch, call));
                            }
                            let reply = matches!(item.entry, Entry::Message { reply: true, .. });
                            self.replied |= reply && item.source == Source::Given(self.last);
                            self.claimed |= item.entry == Entry::Spawned { resumed: true };
                            self.journal.push(item.entry);
                        }
                    } else {
                        let spawns = items.iter().any(|i| matches!(i.entry, Entry::Spawned { .. }));
                        self.refused = *written == Written::Refused && spawns;
                        self.failed = true;
                        self.forget_interrupts();
                        self.owed.clear();
                    }
                }
            }
            Input::CloseInbox => self.closed = true,
            Input::Deliver => {}
            Input::Returned => {
                nothing = !self.running();
                if !nothing {
                    self.returned = true;
                    self.closed = true;
                    let dispatches =
                        |asked: &Asked| matches!(asked.want, Want::Op(Request::Dispatch { .. }));
                    let left = self.asked.iter().rfind(|(_, asked)| dispatches(asked));
                    if let Some(op) = left.map(|(op, _)| *op) {
                        self.abandon(op);
                    }
                    self.between = None;
                    self.wake();
                    self.forget_interrupts();
                    self.chains.clear();
                }
            }
            Input::ChildrenClosed => {
                self.children_closed |= self.children;
                self.children = false;
            }
        }
        Expected { asked: None, nothing }
    }

    fn observe(&mut self, effect: &Effect) -> Check {
        if self.over {
            let late = matches!(
                effect,
                Effect::Refused(Error::Closed)
                    | Effect::Reply {
                        reply: Err(Error::Closed
                            | Error::Invalid(_)
                            | Error::NotKept
                            | Error::CallOver
                            | Error::UnknownDelivery)
                            | Ok(Outcome::Ignored),
                        ..
                    }
            );
            ensure!(late, "{effect:?} after the agent was over");
        }
        let halted = self.is_halted();
        match effect {
            Effect::Write(items) => {
                ensure!(self.writing.is_none(), "a write while one is unacknowledged");
                ensure!(!self.finishing, "a write after the finish");
                ensure!(!self.refused, "a write after a refused spawn");
                ensure!(!items.is_empty(), "an empty write");
                let last = items.last().map(|i| &i.entry);
                self.finishing = matches!(last, Some(Entry::Finished { .. }));
                if self.failed {
                    let alone = items.len() == 1 && self.finishing;
                    ensure!(alone, "{items:?} after a failed write");
                }
                if self.resumed && !self.claimed {
                    ensure!(!self.failed && self.stop.is_none(), "a write of a resume that ended");
                    let spawn = Entry::Spawned { resumed: true };
                    ensure!(items[0].entry == spawn, "{items:?} before the spawn");
                    ensure!(self.recovering.is_empty(), "a write before every recovery ended");
                }
                self.check_items(items)?;
                if matches!(last, Some(Entry::Interrupted { .. })) {
                    self.cut_off = None;
                }
                self.writing = Some(items.clone());
            }
            Effect::Reply { op, reply } => {
                let Some(asked) = self.asked.remove(op) else {
                    return Err(format!("a second reply {reply:?} to {op}"));
                };
                self.replied(*op, asked, *reply)?;
            }
            Effect::Refused(error) => {
                ensure!(
                    *error == Error::Closed && (self.closed || self.over),
                    "refused: {error:?}"
                );
            }
            Effect::Queued(n) => {
                ensure!(!self.closed, "a delivery to a closed inbox");
                self.delivered += 1;
                ensure!(*n == self.delivered, "delivery {n}, not {}", self.delivered);
            }
            Effect::Recover(call) => {
                let early = self.resumed && !self.claimed && self.writing.is_none();
                ensure!(early && self.stop.is_none(), "a recovery out of place");
                let now = view(&self.journal);
                ensure!(now.open.contains(call), "recovering {call}, which is not open");
                ensure!(!(self.keep && now.parked.contains(call)), "recovering a parked call");
                self.recovering.push(*call);
            }
            Effect::StopRecovery => {
                ensure!(self.stop.is_some() && !self.recovering.is_empty(), "nothing to stop");
                self.recovering.clear();
            }
            Effect::Run(op) => {
                ensure!(!halted, "a chain started while the agent was halted");
                let request = match self.asked.get(op) {
                    Some(Asked { want: Want::Op(request), .. }) => request.clone(),
                    other => return Err(format!("a chain for {other:?}")),
                };
                let sample = matches!(request, Request::Sample);
                ensure!(self.is_next(*op, sample), "{request:?} overtook an earlier operation");
                ensure!(
                    sample || view(&self.journal).open.is_empty(),
                    "{request:?} ran while calls were open"
                );
                let shares = |op: &u64| matches!(&self.asked[op].want, Want::Op(Request::Sample));
                ensure!(self.calls.is_empty(), "{request:?} beside a tool call");
                ensure!(
                    self.chains.is_empty() || sample && self.chains.keys().all(shares),
                    "{request:?} beside another operation"
                );
                self.check_abandoned(*op)?;
                self.chains.insert(*op, false);
            }
            Effect::Abort { op, cause } => {
                ensure!(self.chains.get(op) == Some(&false), "aborted {op} twice, or not running");
                self.check_cause(*cause)?;
                self.chains.insert(*op, true);
            }
            Effect::StartCall { dispatch, call } => {
                ensure!(!halted, "a call started while the agent was halted");
                let Some(Asked { want: Want::Op(Request::Dispatch { max }), .. }) =
                    self.asked.get(dispatch)
                else {
                    return Err("a call without a dispatch".into());
                };
                ensure!(self.calls.len() < *max.max(&1), "more than {max} calls at once");
                ensure!(self.chains.is_empty(), "a call beside a chain");
                ensure!(view(&self.journal).open.contains(call), "{call} is not open");
                ensure!(self.calls.iter().all(|c| c.call != *call), "{call} started twice");
                ensure!(self.owed.iter().all(|o| o.1 != *call), "{call} started again");
                self.check_abandoned(*dispatch)?;
                let (dispatch, call) = (*dispatch, *call);
                let parked = view(&self.journal).parked.contains(&call);
                self.calls.push(Running { dispatch, call, aborted: false, parked, waiting: false });
            }
            Effect::AbortCall { dispatch, call, cause } => {
                self.check_cause(*cause)?;
                let running = self
                    .calls
                    .iter_mut()
                    .find(|c| (c.dispatch, c.call, c.aborted) == (*dispatch, *call, false));
                let Some(running) = running else {
                    return Err(format!("aborted call {call} twice, or not running"));
                };
                running.aborted = true;
            }
            Effect::Stopped(cause) => {
                ensure!(self.stop == Some(*cause), "stopped for {cause:?}, not {:?}", self.stop);
            }
            Effect::CloseChildren(cause) => {
                ensure!(self.returned && !self.children, "children closed out of place");
                let expected = self.stop.unwrap_or(Cause::ParentFinished);
                ensure!(*cause == expected, "children closed for {cause:?}");
                self.children = true;
            }
            Effect::Over { journaled } => {
                let last = self.journal.last();
                let finished = self.finishing && matches!(last, Some(Entry::Finished { .. }));
                ensure!(*journaled == finished, "over, journaled: {journaled}");
                let unclaimed = self.resumed && !self.claimed;
                let refused = self.refused;
                ensure!(
                    finished || self.finishing || unclaimed || refused,
                    "over without a finish"
                );
                self.over = true;
            }
        }
        Ok(())
    }

    /// A stop, a failure, or an interrupt that is not journaled yet.
    fn is_halted(&self) -> bool {
        let unreported = |op: &u64| self.asked.contains_key(op);
        self.stop.is_some() || self.failed || self.untold.iter().any(unreported)
    }

    fn check_cause(&self, cause: Cause) -> Check {
        let expected = self.stop.unwrap_or(Cause::Cancelled);
        ensure!(cause == expected || self.failed, "told {cause:?}, not {expected:?}");
        Ok(())
    }

    fn check_items(&self, items: &[Item]) -> Check {
        let mut journal = self.journal.clone();
        for (at, item) in items.iter().enumerate() {
            let entry = &item.entry;
            ensure!(may_follow(&journal, entry), "{entry:?} breaks a rule after {journal:?}");
            let now = view(&journal);
            match item.source {
                Source::Cancelled => {
                    ensure!(self.runs_none(entry), "answered a call that is still running");
                }
                Source::Unknown => {
                    ensure!(self.stop == Some(Cause::ShutDown), "unknown without a shutdown");
                    ensure!(self.runs_none(entry), "answered a call that is still running");
                    let parked = answered(entry).iter().any(|c| now.parked.contains(c));
                    ensure!(!(parked && self.keep), "a shutdown answered a parked call");
                }
                Source::Recovered => {
                    let kept = |c: &&u64| !(self.keep && now.parked.contains(c));
                    let expected: Vec<u64> = now.open.iter().filter(kept).copied().collect();
                    ensure!(answered(entry) == expected, "recovered {entry:?}, not {expected:?}");
                    ensure!(self.recovering.is_empty(), "answered before every recovery ended");
                }
                Source::Returned { dispatch, call } => {
                    ensure!(answered(entry) == [call], "{entry:?} is not call {call}'s");
                    ensure!(self.owed.contains(&(dispatch, call)), "{call} returned nothing");
                }
                Source::Interrupt(op) => {
                    let ends = matches!(entry, Entry::Interrupted { note }
                        if *note == (at > 0 && items[at - 1].source == item.source));
                    let next = items.get(at + 1).map(|i| (&i.entry, i.source));
                    let told = next == Some((&Entry::Interrupted { note: true }, item.source));
                    ensure!(ends || told, "a note without its interrupt");
                    let waits = self.asked.get(&op).map(|a| &a.want);
                    ensure!(waits == Some(&Want::Interrupt), "the interrupt of {waits:?}");
                }
                Source::Cut(_) => {
                    let assistant = matches!(entry, Entry::Message { reply: true, message }
                        if message.uses.is_empty() && message.role == Role::Assistant);
                    ensure!(assistant, "{entry:?} is no cut-off reply");
                    let last = items.last().map(|i| &i.entry);
                    let told = matches!(last, Some(Entry::Interrupted { .. }));
                    ensure!(told, "a cut-off reply without an interrupt");
                }
                Source::Given(_) | Source::Agent => {
                    let interrupt = matches!(entry, Entry::Interrupted { .. });
                    ensure!(!interrupt, "an interrupt of no request");
                    if let Source::Given(op) = item.source
                        && *entry != Entry::Record
                    {
                        self.check_abandoned(op)?;
                    }
                }
            }
            if let Entry::Finished { cause } = entry {
                ensure!(*cause == self.stop, "finished for {cause:?}, not {:?}", self.stop);
                ensure!(at + 1 == items.len(), "entries after the finish");
                ensure!(self.calls.is_empty(), "finished while calls ran");
                ensure!(self.chains.is_empty(), "finished while a chain ran");
                let spawning = !self.returned && self.failed;
                ensure!(self.children_closed || spawning, "finished before its sub-agents");
                if !self.failed {
                    let kept = |c: &u64| self.keep && now.parked.contains(c);
                    ensure!(now.open.iter().all(kept), "finished with {:?} open", now.open);
                    let cancelled =
                        matches!(self.stop, Some(Cause::Cancelled | Cause::ParentFinished));
                    ensure!(now.open.is_empty() || !cancelled, "a cancel left calls open");
                    ensure!(
                        self.answered_abandoned(&journal),
                        "finished before the calls of a dropped dispatch, {:?}, were answered",
                        self.abandoned
                    );
                    let was = view(&self.journal).parked;
                    let mut given = items[..at].iter().flat_map(|item| answered(&item.entry));
                    let kept = self.keep && !cancelled;
                    ensure!(
                        !kept || given.all(|c| !was.contains(&c)),
                        "the finish answered a parked call"
                    );
                }
            }
            if let Entry::Spawned { resumed } = entry {
                ensure!(*resumed == self.resumed, "spawned, resumed: {resumed}");
            }
            if matches!(entry, Entry::Interrupted { .. }) {
                let cut = items.iter().find_map(|item| match item.source {
                    Source::Cut(op) => Some(op),
                    _ => None,
                });
                ensure!(cut == self.cut_off, "{cut:?} cut off, not {:?}", self.cut_off);
            }
            if matches!(entry, Entry::Parked(_)) {
                ensure!(self.keep, "parked without the opt-in");
            }
            journal.push(entry.clone());
        }
        Ok(())
    }

    fn runs_none(&self, entry: &Entry) -> bool {
        answered(entry).iter().all(|c| self.calls.iter().all(|r| r.call != *c))
    }

    fn replied(&mut self, op: u64, asked: Asked, reply: Reply) -> Check {
        if self.chains.contains_key(&op) {
            return Err(format!("{asked:?} answered {reply:?} while its chain ran"));
        }
        if asked.want == Want::Op(Request::Step) && reply.is_ok() {
            // An operation asked for since begins at once, or its calls are answered if it is a
            // dispatch that was dropped.
            let last = self.asked.range(op..).all(|(_, a)| !matches!(a.want, Want::Op(_)));
            let left = !view(&self.journal).open.is_empty();
            self.between = (last && left && self.abandoned.2 < op).then_some(op);
        }
        self.rest_if_idle();
        if matches!(asked.want, Want::Op(_)) && reply != Err(Error::Dropped) {
            self.check_abandoned(op)?;
        }
        let durable = !self.failed;
        match (&asked.want, reply) {
            (Want::Receive(Receive::Take), Err(error)) => {
                ensure!(error == Error::Closed, "a take failed: {error:?}");
                let drained = self.closed && self.taken == self.delivered;
                ensure!(drained || !self.running(), "closed with deliveries queued");
            }
            (_, Err(Error::Journal)) => {
                ensure!(self.failed && !self.refused, "a journal error without one: {asked:?}");
            }
            (_, Err(Error::Dropped)) => {}
            // The policy has dropped what it waited for.
            (Want::Op(_), Err(Error::Closed)) if self.returned => {}
            (Want::Interrupt, Ok(Outcome::Reported)) => {
                ensure!(self.reports() > asked.reports, "{op} reported, and not journaled");
                self.reported = op;
            }
            (Want::Interrupt, Ok(Outcome::Ignored)) => {
                ensure!(self.pending != Some(op), "the interrupt of current work ignored");
                ensure!(!asked.reporting || self.failed, "an interrupt ignored late");
                ensure!(self.marks.iter().all(|m| m.1 != op), "a queued delivery's was ignored");
            }
            (Want::Interrupt, Err(Error::Invalid(_) | Error::UnknownDelivery)) => {}
            (Want::Record, reply) => {
                ensure!(
                    reply == Ok(Outcome::Completed) || reply == Err(Error::Closed),
                    "{reply:?}"
                );
                let written = self.journal[asked.entries..].contains(&Entry::Record);
                ensure!(written || reply.is_err(), "a record that is not durable");
                let takes = matches!(self.state.phase(), Phase::Running | Phase::Finishing);
                ensure!(reply.is_ok() || !takes, "a record refused while the agent runs");
            }
            (Want::Op(request), reply) if self.failed => {
                let refused = !self.running() && reply == Err(Error::Closed);
                ensure!(refused, "{request:?} hid the failed write behind {reply:?}");
            }
            (_, Err(Error::Stopped(cause))) => {
                let unwritten = self.writing.is_none() && self.journal.len() == self.found;
                let start = matches!(asked.want, Want::Start(_));
                ensure!(!start || unwritten, "a start stopped after its write");
                ensure!(self.stop == Some(cause), "stopped for {cause:?}, not {:?}", self.stop);
            }
            (Want::Op(request), Err(Error::Interrupted)) => {
                ensure!(!asked.stopped, "{request:?} hid a stop behind an interrupt");
                self.told(op, &asked)?;
                let quiet = matches!(request, Request::Push(_) | Request::Checkpoint(_));
                ensure!(!quiet, "{request:?} reported an interrupt");
            }
            (Want::Receive(how), reply) => match reply {
                Ok(Outcome::Took(n)) => {
                    self.taken += 1;
                    ensure!(n == self.taken && n <= self.delivered, "took {n} out of order");
                    ensure!(*how == Receive::Take, "{how:?} took");
                    self.wake();
                    if let Some(at) = self.marks.iter().position(|m| m.0 == n) {
                        let mark = self.marks.remove(at);
                        self.work(mark.1);
                    }
                }
                Ok(Outcome::Ready) => {
                    ensure!(self.taken < self.delivered, "ready with nothing queued");
                    ensure!(self.stop.is_none(), "ready after a stop");
                    if *how == Receive::Ready {
                        self.check_hides_none()?;
                        if self.idle {
                            self.ready.push(op);
                        }
                    }
                }
                Ok(Outcome::Empty) => {
                    ensure!(self.taken == self.delivered && *how == Receive::Take, "empty")
                }
                Err(Error::Closed) => {
                    let drained = self.closed && self.taken == self.delivered;
                    ensure!(drained || !self.running(), "closed with deliveries queued");
                    if *how == Receive::Ready {
                        self.check_hides_none()?;
                        self.wake();
                    }
                }
                Err(Error::Interrupted) => {
                    ensure!(self.closed && *how == Receive::Ready, "a wait interrupted");
                    self.told(op, &asked)?;
                }
                other => return Err(format!("{how:?} answered {other:?}")),
            },
            (Want::Op(request), reply) => {
                let next = reply.is_err() || self.is_next(op, *request == Request::Sample);
                ensure!(next, "{request:?} overtook an earlier operation");
                ensure!(
                    !(asked.stopped && durable),
                    "{request:?} was stopped and answered {reply:?}"
                );
                ensure!(
                    !(asked.interrupted && durable && self.stop.is_none()),
                    "{request:?} was interrupted and answered {reply:?}"
                );
                let written = &self.journal[asked.entries.min(self.journal.len())..];
                match (request, reply) {
                    (Request::Dispatch { .. }, Ok(_)) => {
                        ensure!(view(&self.journal).open.is_empty(), "a dispatch left calls open");
                    }
                    (Request::Call | Request::Step, Ok(_)) => {
                        let replied =
                            written.iter().any(|e| matches!(e, Entry::Message { reply: true, .. }));
                        ensure!(replied, "a call whose reply is not durable");
                    }
                    (Request::Sample, Ok(_)) => {
                        ensure!(written.contains(&Entry::Record), "a sample not recorded");
                        ensure!(!self.spoilt.contains(&op), "a sample without a reply");
                    }
                    (Request::Push(messages), Ok(_)) => {
                        let holds = |m| {
                            written.iter().any(
                                |e| matches!(e, Entry::Message { message, .. } if message == m),
                            )
                        };
                        ensure!(messages.iter().all(holds), "a push that is not durable");
                    }
                    (Request::Checkpoint(messages), Ok(_)) => {
                        let holds = written
                            .iter()
                            .any(|e| matches!(e, Entry::Checkpoint(c) if c.messages == *messages));
                        ensure!(holds, "a checkpoint that is not durable");
                    }
                    (Request::Context, Ok(_)) => {}
                    (_, Err(Error::Invalid(_))) => {}
                    (
                        Request::Context | Request::Call | Request::Step | Request::Sample,
                        Err(Error::Failed),
                    ) => {}
                    (_, Err(Error::Closed)) => {
                        ensure!(!self.running(), "{request:?} refused while running");
                    }
                    (request, reply) => return Err(format!("{request:?} answered {reply:?}")),
                }
            }
            (Want::Park(call) | Want::Unpark(call), reply) => {
                let on = matches!(asked.want, Want::Park(_));
                match reply {
                    Ok(Outcome::Completed) => {
                        let now = view(&self.journal);
                        if self.calls.iter().any(|c| c.call == *call) {
                            ensure!(on == now.parked.contains(call), "parked: {on} is not durable");
                        }
                    }
                    Err(error) if on => ensure!(self.refusal == Some(error), "refused: {error:?}"),
                    Err(Error::CallOver) => {}
                    other => return Err(format!("a park answered {other:?}")),
                }
            }
            (Want::Start(seed), Ok(Outcome::Completed)) => {
                ensure!(!asked.stopped, "started after a stop");
                let now = view(&self.journal);
                let kept = |c: &u64| self.keep && now.parked.contains(c) || !seed.is_empty();
                ensure!(now.open.iter().all(kept), "started with {:?} open", now.open);
                ensure!(now.messages.ends_with(seed), "started without its seed");
                ensure!(self.journal.len() > self.found, "started before its spawn was durable");
                ensure!(self.running(), "started and does not run");
                ensure!(!self.resumed || self.claimed, "a resume whose spawn is not durable");
            }
            (Want::Start(_), Err(Error::Stale)) => {
                ensure!(self.resumed && self.refused, "stale");
            }
            (Want::Start(_), Err(Error::AlreadyJournaled)) => {
                ensure!(!self.resumed && self.refused, "already journaled");
            }
            (Want::Start(_), Err(Error::Invalid(_) | Error::Closed)) => {}
            (want, reply) => return Err(format!("{want:?} answered {reply:?}")),
        }
        Ok(())
    }

    /// A wait for input ends without a word of the pending interrupt, which someone else reports.
    fn check_hides_none(&self) -> Check {
        let other = self.works() || self.waits();
        ensure!(self.pending.is_none() || other, "a wait hid {:?}", self.pending);
        Ok(())
    }

    fn after(&self, before: &World, effects: &[Effect]) -> Check {
        ensure!(self.state.stop() == self.stop, "the recorded cause changed");
        ensure!(before.stop.is_none() || self.stop == before.stop, "the first cause was replaced");
        if self.state.phase() == Phase::New {
            return Ok(());
        }
        // Compared where they can differ: once something is durable, or a resume read the journal.
        if self.journal.len() != before.journal.len()
            || self.state.history() != before.state.history()
        {
            let history = self.state.history();
            let now = view(&self.journal);
            ensure!(
                history.open() == now.open
                    && history.turns() as usize == now.turns
                    && history.is_empty() == now.messages.is_empty()
                    && history.ends_in_reply() == now.reply
                    && history.is_interrupted() == now.interrupted
                    && history.parked().len() == now.parked.len()
                    && now.parked.iter().all(|c| history.parked().contains(c)),
                "the history is {history:?}, and the journal says {now:?}"
            );
            ensure!(
                replay(&self.journal).as_ref() == Ok(history),
                "the journal replays to another"
            );
            let newest = self.journal.iter().rposition(|e| matches!(e, Entry::Checkpoint(_)));
            let suffix = &self.journal[newest.unwrap_or(0)..];
            ensure!(replay(suffix).as_ref() == Ok(history), "its newest checkpoint does");
        }
        let waiting = self.only_waits();
        ensure!(self.state.is_waiting() == waiting, "waiting: {}", !waiting);
        // Whatever halts the agent reaches everything that runs, in that step.
        // With the inbox closed, see `only_waits`.
        if (self.stop.is_some() || self.failed) && !self.closed {
            let waits = self.asked.values().any(|a| matches!(a.want, Want::Receive(_)));
            ensure!(!waits, "a wait outlived the stop or the failure");
        }
        let left = |c: &Running| !self.asked.contains_key(&c.dispatch);
        ensure!(self.calls.iter().all(|c| c.aborted || !left(c)), "a dropped dispatch runs on");
        if self.is_halted() {
            ensure!(self.chains.values().all(|aborted| *aborted), "a chain not told to stop");
            ensure!(self.calls.iter().all(|c| c.aborted), "a call not told to stop");
        }
        if let Some(Entry::Interrupted { .. }) = self.journal.last()
            && before.writing.is_some()
            && self.journal.len() > before.journal.len()
        {
            let told = effects
                .iter()
                .filter(|e| matches!(e, Effect::Reply { reply: Ok(Outcome::Reported), .. }));
            ensure!(told.count() == 1, "an interrupt journaled and not reported once");
        }
        ensure!(!self.over || self.asked.is_empty(), "over with {:?} unanswered", self.asked);
        Ok(())
    }

    /// Answer everything the kernel waits for, but not the policy or anyone outside.
    fn obligation(&self, kind: usize) -> Option<Input> {
        if self.writing.is_some() {
            return Some(Input::Written(Written::Durable));
        }
        if let Some(call) = self.recovering.first() {
            return Some(Input::Recovered(*call));
        }
        if let Some((op, aborted)) = self.chains.iter().next() {
            let assistant = Message { role: Role::Assistant, uses: vec![], results: vec![] };
            return Some(match self.asked.get(op).map(|a| &a.want) {
                Some(Want::Op(Request::Context)) => {
                    Input::ContextEnded { op: *op, end: ContextEnd::Same }
                }
                _ => {
                    let reply = (!aborted).then_some(assistant);
                    Input::ModelEnded { op: *op, reply, text: kind.is_multiple_of(2) }
                }
            });
        }
        if let Some(running) = self.calls.first() {
            let end = if running.aborted && !kind.is_multiple_of(3) {
                CallEnd::Stopped
            } else {
                CallEnd::Returned
            };
            return Some(Input::CallEnded { dispatch: running.dispatch, call: running.call, end });
        }
        self.children.then_some(Input::ChildrenClosed)
    }

    fn settle(&mut self, kind: usize) -> Check {
        // Nothing takes more steps than answering what is outstanding and what follows from it.
        for _ in 0..60 {
            let Some(next) = self.obligation(kind) else { return Ok(()) };
            self.feed(next.clone()).map_err(|e| format!("settling, {next:?}: {e}"))?;
        }
        Err("it does not settle".into())
    }

    /// From here, answering what is outstanding answers every request but a wait or an interrupt,
    /// and once the policy returns, the agent ends in a bounded number of steps.
    pub fn check_progress(&self, kind: usize) -> Check {
        let mut world = self.clone();
        world.settle(kind)?;
        ensure!(world.owed.is_empty(), "the results of {:?} are lost", world.owed);
        for (op, asked) in &world.asked {
            ensure!(
                matches!(asked.want, Want::Receive(_) | Want::Interrupt),
                "{op}, {asked:?}, is never answered"
            );
        }
        let started = world.state.phase() != Phase::New && !world.over;
        if world.running() && !world.failed {
            let now = view(&world.journal);
            ensure!(
                !(world.unseen && world.replied) || now.open.is_empty(),
                "a dropped model call left {:?} open",
                now.open
            );
            ensure!(
                world.answered_abandoned(&world.journal),
                "a dropped dispatch, {:?}, left {:?} open",
                world.abandoned,
                now.open
            );
        }
        for stop in [None, Some(Cause::Cancelled), Some(Cause::ShutDown)] {
            let mut ending = self.clone();
            if let Some(cause) = stop {
                ending.feed(Input::Stop(cause))?;
            }
            // A start being journaled completes whatever stops it, and its policy then runs and
            // returns.
            ending.settle(kind)?;
            if ending.running() {
                ending.feed(Input::Returned)?;
                ending.settle(kind)?;
            }
            ensure!(!started || ending.over, "stopped for {stop:?}, it never ends");
            if ending.resumed && !ending.claimed {
                let same = ending.journal.len() == ending.found;
                ensure!(same, "a resume that ended early wrote something");
            } else if ending.over && !ending.failed && !ending.refused {
                let last = ending.journal.last();
                ensure!(matches!(last, Some(Entry::Finished { .. })), "its last entry is {last:?}");
            }
        }
        Ok(())
    }
}

struct Expected {
    asked: Option<Asked>,
    /// The input means nothing here, so the kernel must ignore it.
    nothing: bool,
}

fn is_note(note: &Option<Message>) -> bool {
    note.as_ref().is_none_or(|n| n.role == Role::User && n.uses.is_empty())
}

/// The calls the results in `entry` answer.
fn answered(entry: &Entry) -> Vec<u64> {
    match entry {
        Entry::Message { message, .. } => message.results.clone(),
        _ => Vec::new(),
    }
}

fn ticket(input: &Input) -> Option<u64> {
    match input {
        Input::Spawn { op, .. }
        | Input::Resume { op, .. }
        | Input::Begin { op, .. }
        | Input::Record { op }
        | Input::Park { op, .. }
        | Input::Unpark { op, .. }
        | Input::Receive { op, .. }
        | Input::Interrupt { op, .. }
        | Input::InterruptDelivery { op, .. } => Some(*op),
        _ => None,
    }
}
