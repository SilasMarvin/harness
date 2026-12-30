//! What holds of a state between any two steps, and which tickets it owes an answer: all that the
//! tests need of its private fields.

use super::Op;
use super::Phase;
use super::State;
use super::Then;
use super::after_all;
use super::check_note;
use super::give;
use super::results;
use crate::ids::CallId;
use crate::ids::Ticket;
use crate::io::Item;
use crate::io::Receive;
use crate::io::Request;
use crate::io::Source;
use crate::rules::Entry;
use crate::rules::History;

type Holds = Result<(), &'static str>;

macro_rules! holds {
    ($cond:expr, $clause:literal) => {
        if !$cond {
            return Err($clause);
        }
    };
}

fn distinct<T: Ord + Clone>(items: &[T]) -> bool {
    let mut sorted = items.to_vec();
    sorted.sort();
    sorted.windows(2).all(|two| two[0] != two[1])
}

/// `implies(a, b)`: b holds wherever a does.
fn implies(a: bool, b: bool) -> bool {
    !a || b
}

impl State {
    /// Whether the state is sound while the journal holds `flight`, the write it has not
    /// acknowledged. The error names the clause that is broken.
    pub(crate) fn invariant(&self, flight: Option<&[Item]>) -> Holds {
        let after = self.writes_hold(flight)?;
        self.phase_holds()?;
        self.op_holds()?;
        self.calls_hold(&after)?;
        self.inbox_holds()?;
        self.progress_holds()?;
        let mut held = self.owed();
        holds!(implies(self.phase == Phase::Over, held.is_empty()), "nothing is owed at the end");
        // Those answered already, whose calls or whose record are still in progress.
        held.extend(self.landed);
        held.extend(&self.roused);
        held.extend(self.thens().filter_map(|then| match then {
            Then::Sampled { op } if self.samples.iter().all(|s| s.op != *op) => Some(*op),
            _ => None,
        }));
        held.extend(self.pending.iter().filter(|p| p.dropped).map(|p| p.op));
        if let Op::Dispatch { op, .. } | Op::Writing { op } = self.op
            && self.dropped
        {
            held.push(op);
        }
        holds!(distinct(&held), "a ticket is held once");
        holds!(held.iter().all(|op| *op <= self.ticket), "a held ticket was used");
        Ok(())
    }

    /// The tickets that wait for an answer.
    pub(crate) fn owed(&self) -> Vec<Ticket> {
        let mut owed = Vec::new();
        owed.extend(self.resume.iter().map(|r| r.op));
        for then in self.thens() {
            match then {
                Then::Spawned { op } | Then::Resumed { op } | Then::Recorded { op } => {
                    owed.push(*op)
                }
                Then::Call { tell, .. } => owed.extend(*tell),
                Then::Reported { interrupt } => owed.push(*interrupt),
                // Counted by the operation or the sample.
                Then::Done { .. } | Then::Sampled { .. } | Then::Finished => {}
            }
        }
        match self.op {
            Op::Context { op, .. }
            | Op::Call { op, .. }
            | Op::Dispatch { op, .. }
            | Op::Writing { op }
                if !self.dropped =>
            {
                owed.push(op);
            }
            _ => {}
        }
        owed.extend(&self.telling);
        owed.extend(self.pending.iter().filter(|p| !p.dropped).map(|p| p.op));
        owed.extend(self.samples.iter().map(|s| s.op));
        owed.extend(self.waits.iter().map(|w| w.op));
        owed.extend(self.interrupt.iter().map(|i| i.op));
        owed.extend(self.marks.iter().map(|m| m.interrupt.op));
        owed
    }

    pub(crate) fn last_ticket(&self) -> Ticket {
        self.ticket
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.failed
    }

    /// A rough sort of state: its phase, its operation, how much is queued, and what else is going
    /// on.
    pub(crate) fn kind(&self) -> (Phase, u8, usize, [bool; 5]) {
        let op = match self.op {
            Op::None => 0,
            Op::Context { .. } => 1,
            Op::Call { .. } => 2,
            Op::Dispatch { .. } => 3,
            Op::Writing { .. } => 4,
            Op::Reporting { .. } => 5,
        };
        let more = [
            self.failed || self.stop.is_some(),
            self.dropped || self.landed.is_some(),
            self.interrupt.is_some(),
            self.calls.iter().any(|c| c.writes > 0),
            !self.pending.is_empty() || !self.samples.is_empty(),
        ];
        (self.phase, op, self.queue.len().min(2), more)
    }

    /// Put the field of `other` that `pick` chooses in place of this state's. True if it is the
    /// write in flight, whose items are the caller's to move.
    pub(crate) fn splice(&mut self, other: &State, pick: usize) -> bool {
        macro_rules! fields {
            ($($field:ident)*) => {{
                let State { $($field),* } = other;
                let at = pick % [$(stringify!($field)),*].len();
                let mut field = 0;
                $(
                    if field == at {
                        self.$field = $field.clone();
                    }
                    field += 1;
                )*
                let _ = field;
                at == 0
            }};
        }
        fields!(
            writing keep_parked phase history stop failed ticket resume queue op dropped landed
            stepping pending samples calls queued taken inbox_closed waits resting roused served interrupt
            untold marks telling children_closed
        )
    }

    /// Make every queued write one that the rules forbid.
    pub(crate) fn spoil_queue(&mut self) {
        for write in &mut self.queue {
            write.items = vec![Item { entry: Entry::Unparked(CallId::MAX), source: Source::Agent }];
        }
    }

    /// What the writes not yet acknowledged are for, oldest first.
    fn thens(&self) -> impl Iterator<Item = &Then> {
        self.writing.iter().map(|w| &w.then).chain(self.queue.iter().map(|w| &w.then))
    }

    fn count(&self, of: impl Fn(&Then) -> bool) -> usize {
        self.thens().filter(|then| of(then)).count()
    }

    /// Returns the history once every write is durable.
    fn writes_hold(&self, flight: Option<&[Item]>) -> Result<History, &'static str> {
        let now = &self.history;
        holds!(distinct(now.open()), "open calls are distinct");
        holds!(distinct(now.parked()), "parked calls are distinct");
        holds!(now.parked().iter().all(|c| now.open().contains(c)), "a parked call is open");
        holds!(implies(now.is_interrupted(), now.open().is_empty()), "an interrupt leaves none");
        let blank = now.open().is_empty() && now.turns() == 0 && !now.ends_in_reply();
        holds!(implies(now.is_empty(), blank), "an empty history has nothing");

        holds!(self.writing.is_some() == flight.is_some(), "one write is in flight");
        holds!(implies(!self.queue.is_empty(), self.writing.is_some()), "the journal is not idle");
        let mut after = now.clone();
        let flying = self.writing.iter().zip(flight).map(|(w, items)| (&w.then, items));
        let queued = self.queue.iter().map(|w| (&w.then, w.items.as_slice()));
        for (then, items) in flying.chain(queued) {
            let Ok(next) = after_all(&after, items) else { return Err("every write is allowed") };
            holds!(!items.is_empty(), "a write has items");
            match then {
                Then::Recorded { .. } | Then::Sampled { .. } => {
                    holds!(matches!(items, [Item { entry: Entry::Record, .. }]), "a record alone");
                    holds!(next == after, "a record changes nothing");
                }
                Then::Call { call, .. } => {
                    let own = match items {
                        [Item { entry: Entry::Parked(id) | Entry::Unparked(id), .. }] => id == call,
                        [Item { entry, .. }] => *entry == results(vec![*call]),
                        _ => false,
                    };
                    holds!(own, "a write for a call is about it");
                }
                _ => {}
            }
            after = next;
        }
        if let (Some(writing), Some(items)) = (&self.writing, flight) {
            holds!(after_all(now, items) == Ok(writing.after.clone()), "the history once durable");
        }
        let finish = |then: &Then| matches!(then, Then::Finished);
        holds!(implies(self.failed, self.thens().all(finish)), "a failure leaves the finish");
        Ok(after)
    }

    fn phase_holds(&self) -> Holds {
        let idle = matches!(self.op, Op::None)
            && self.pending.is_empty()
            && self.samples.is_empty()
            && self.calls.is_empty()
            && self.telling.is_empty()
            && self.waits.is_empty()
            && self.landed.is_none()
            && !self.dropped;
        let uninterrupted = self.interrupt.is_none() && self.marks.is_empty();
        let thens: Vec<&Then> = self.thens().collect();
        let ends = |then: &&Then| {
            matches!(then, Then::Spawned { .. } | Then::Resumed { .. } | Then::Finished)
        };
        holds!(implies(self.resume.is_some(), self.phase == Phase::Starting), "only a start");
        let closed = matches!(self.phase, Phase::Finishing | Phase::Closing | Phase::Over);
        holds!(implies(self.children_closed, closed), "children close after the return");
        match self.phase {
            Phase::New => {
                holds!(self.history == History::new() && !self.failed, "nothing is journaled yet");
                holds!(idle && thens.is_empty() && self.interrupt.is_none(), "nothing began");
                holds!(self.taken == 0 && !self.resting, "nothing was taken");
            }
            Phase::Starting => {
                holds!(idle && !self.failed, "nothing began");
                holds!(self.taken == 0 && !self.resting, "nothing was taken");
                self.start_holds(&thens)?;
            }
            Phase::Running => {
                holds!(!thens.iter().any(ends), "the start is over, the finish not due")
            }
            Phase::Finishing => {
                holds!(!thens.iter().any(ends), "the start is over, the finish not due");
                let rest = self.pending.iter().all(|p| p.dropped)
                    && self.samples.is_empty()
                    && self.telling.is_empty()
                    && self.waits.is_empty()
                    && self.landed.is_none();
                holds!(rest && uninterrupted && self.inbox_closed, "the policy is gone");
                let ending = match self.op {
                    Op::None => !self.children_closed,
                    Op::Dispatch { .. } | Op::Writing { .. } => self.dropped,
                    Op::Reporting { .. } => true,
                    Op::Context { .. } | Op::Call { .. } => false,
                };
                holds!(ending, "the finish waits for something");
            }
            Phase::Closing => {
                holds!(idle && uninterrupted, "nothing is left");
                let Some((last, earlier)) = thens.split_last() else {
                    return Err("the finish is queued");
                };
                holds!(matches!(last, Then::Finished), "the finish is last");
                let records = |t: &&Then| matches!(t, Then::Recorded { .. } | Then::Sampled { .. });
                holds!(earlier.iter().all(records), "records alone come before the finish");
            }
            Phase::Over => {
                holds!(idle && uninterrupted && thens.is_empty(), "nothing is left");
                holds!(self.inbox_closed, "the inbox is closed");
            }
        }
        Ok(())
    }

    fn start_holds(&self, thens: &[&Then]) -> Holds {
        let Some(resume) = &self.resume else {
            let start = matches!(thens, [Then::Spawned { .. } | Then::Resumed { .. }]);
            holds!(start, "a start is being journaled");
            return Ok(());
        };
        let left = &resume.recovering;
        holds!(thens.is_empty(), "a resume journals nothing while it recovers");
        holds!(!left.is_empty(), "something recovers");
        holds!(left.iter().all(|c| resume.answer.contains(c)), "a call to answer recovers");
        holds!(self.stop.is_none(), "a stop ends the recovery");
        let entry = results(resume.answer.clone());
        let mut items = vec![Item { entry, source: Source::Recovered }];
        give(&mut items, resume.op, resume.seed.clone());
        holds!(after_all(&self.history, &items).is_ok(), "what a resume appends is allowed");
        Ok(())
    }

    fn op_holds(&self) -> Holds {
        let none_open = self.history.open().is_empty();
        let free = matches!(self.op, Op::None);
        let done = self.count(|t| matches!(t, Then::Done { .. }));
        let own = match self.op {
            Op::Writing { op } => {
                usize::from(self.thens().any(|t| matches!(t, Then::Done { op: o, .. } if *o == op)))
            }
            _ => 0,
        };
        holds!(done == own, "the last write of an operation is that of the one in progress");
        holds!(matches!(self.op, Op::Writing { .. }) == (done == 1), "an operation has one");
        let reporting = matches!(self.op, Op::Reporting { .. });
        let reports = self.count(|t| matches!(t, Then::Reported { .. }));
        holds!(reports == usize::from(reporting), "a report is in progress");
        holds!(implies(!self.telling.is_empty(), reporting), "a report tells");

        let chain = match self.op {
            Op::Context { cut, .. } => Some(cut),
            Op::Call { cut, .. } => {
                holds!(self.history.turns() < u32::MAX, "a turn can be counted");
                Some(cut)
            }
            _ => None,
        };
        holds!(implies(chain.is_some(), none_open), "no call is open during a chain");
        let droppable = matches!(self.op, Op::Dispatch { .. } | Op::Writing { .. });
        holds!(implies(self.dropped, droppable), "a dropped operation goes on for its calls");

        for sample in &self.samples {
            let record = |t: &Then| matches!(t, Then::Sampled { op } if *op == sample.op);
            holds!(self.count(record) == usize::from(sample.ended), "an ended sample is recorded");
            let running = sample.cut && !sample.ended;
            holds!(implies(sample.by.is_some(), running), "an interrupt cut a running sample");
            let known = implies(running && self.can_be_interrupted(), sample.by.is_some());
            holds!(known, "a cut sample knows its interrupt");
            // None begins during a report, so the interrupt that is reported cut them all, or one
            // before it did.
            let pending = self.interrupt.as_ref().map(|i| i.op);
            let earlier = sample.by.is_none() || sample.by != pending;
            let before = (sample.cut || sample.ended) && earlier;
            holds!(implies(reporting, before), "a sample beside a report is older than it");
        }
        let beside = self.phase == Phase::Running && (free || reporting);
        holds!(implies(!self.samples.is_empty(), beside), "samples run alone");

        let order: Vec<Ticket> = self.pending.iter().map(|p| p.op).collect();
        holds!(order.is_sorted_by(|a, b| a < b), "operations wait in order");
        let answers = |request: &Request| matches!(request, Request::Dispatch { .. });
        let kept = self.pending.iter().all(|p| implies(p.dropped, answers(&p.request)));
        holds!(kept, "only a dropped dispatch still waits");
        if let Some(next) = self.pending.first() {
            let sample = matches!(next.request, Request::Sample);
            holds!(!free || !self.samples.is_empty() && !sample, "the next operation cannot begin");
        }

        if self.landed.is_some() {
            let last = free && self.samples.is_empty() && self.pending.is_empty();
            holds!(last && self.phase == Phase::Running, "nothing follows a landed reply");
            holds!(!none_open, "a landed reply left calls open");
        }

        if self.stepping {
            let begun = !matches!(self.phase, Phase::New | Phase::Starting);
            holds!(begun, "a step began while the policy ran");
            let other = matches!(self.op, Op::Context { .. }) || !self.samples.is_empty();
            holds!(!other, "a step began last");
        }

        let halted = self.stop.is_some() || self.failed || self.interrupt.is_some();
        let samples = self.samples.iter().all(|s| s.cut || s.ended);
        holds!(implies(halted, chain != Some(false) && samples), "a halt reaches every chain");
        let calls = self.calls.iter().all(|c| c.cut || c.ended);
        holds!(implies(halted || self.dropped, calls), "a halt reaches every call");
        Ok(())
    }

    fn calls_hold(&self, after: &History) -> Holds {
        let dispatching = matches!(self.op, Op::Dispatch { .. });
        holds!(dispatching != self.calls.is_empty(), "a dispatch lasts as long as its calls");
        let ids: Vec<CallId> = self.calls.iter().map(|c| c.id).collect();
        holds!(distinct(&ids), "a call runs once");
        let halted = self.failed || self.dropped || self.stop.is_some() || self.interrupt.is_some();
        let in_order = self.history.open().starts_with(&ids);
        holds!(halted || in_order, "calls start in the order of the open ones");
        holds!(halted || self.calls.iter().all(|c| !c.cut), "only a halt cuts a call");
        for then in self.thens() {
            if let Then::Call { call, .. } = then {
                holds!(ids.contains(call), "a write is for a call of the dispatch");
            }
        }
        for call in &self.calls {
            let id = call.id;
            holds!(self.history.open().contains(&id), "a call in progress is open");
            let writes = self.count(|t| matches!(t, Then::Call { call, .. } if *call == id));
            holds!(call.writes == writes, "the writes of a call are counted");
            holds!(implies(call.ended, writes > 0), "an ended call waits for its writes");
            holds!(
                implies(call.waiting, call.parked && self.keep_parked),
                "a call that waits is parked"
            );
            if after.open().contains(&id) {
                let parked = after.parked().contains(&id);
                holds!(self.failed || call.parked == parked, "a call is parked once durable");
            } else {
                holds!(call.ended, "a call with a result has ended");
            }
        }
        if dispatching {
            for id in self.history.open().iter().filter(|id| !ids.contains(id)) {
                let parked = |history: &History| history.parked().contains(id);
                let same = after.open().contains(id) && parked(after) == parked(&self.history);
                holds!(same, "no write is for another call");
            }
        }
        Ok(())
    }

    fn inbox_holds(&self) -> Holds {
        holds!(self.served <= self.taken && self.taken <= self.queued, "taken in order");
        let marked: Vec<u64> = self.marks.iter().map(|m| m.delivery).collect();
        holds!(distinct(&marked), "a delivery is interrupted once");
        let queued = marked.iter().all(|d| self.taken < *d && *d <= self.queued);
        holds!(queued, "a marked delivery is queued");
        if !self.waits.is_empty() {
            let runs = self.stop.is_none() && !self.failed && self.phase == Phase::Running;
            holds!(runs, "a wait can be answered");
            holds!(self.waits.iter().all(|w| w.how != Receive::Take), "a take does not wait");
            if self.inbox_closed {
                let policys = self.waits.iter().all(|w| w.how == Receive::Ready);
                holds!(policys && self.interrupt.is_some(), "a wait is there for an interrupt");
                let settles = match self.op {
                    Op::None => false,
                    Op::Reporting { .. } => self.telling.is_empty(),
                    _ => self.dropped,
                };
                let alone = settles && self.samples.is_empty();
                holds!(alone, "it waits for a dropped operation to settle");
            } else {
                holds!(self.taken == self.queued, "a wait finds nothing queued");
            }
        }
        let engaged = self.is_engaged();
        holds!(implies(self.resting, self.served == self.taken && !engaged), "rest follows work");
        let waits = !self.inbox_closed && self.waits_for_input();
        holds!(implies(!engaged && waits, self.resting), "waiting is rest");
        holds!(implies(self.resting, waits || !self.roused.is_empty()), "a wait leads to rest");
        let due = self.resting && self.taken < self.queued;
        holds!(implies(!self.roused.is_empty(), due), "a roused policy has a delivery to take");

        let held = self.interrupt.iter().chain(self.marks.iter().map(|m| &m.interrupt));
        let notes = held.into_iter().all(|i| check_note(&i.note).is_ok());
        holds!(notes, "a note may be journaled");
        let none = self.interrupt.is_none() && self.marks.is_empty() && self.untold.is_empty();
        holds!(self.can_be_interrupted() || none, "an interrupt can be reported");
        let current = !self.resting && self.phase != Phase::New;
        holds!(implies(self.interrupt.is_some(), current), "an interrupt has its work");

        holds!(distinct(&self.untold), "an interrupt is untold once");
        let left = |i: &Ticket| {
            let waits = self.is_reporting(*i) && !self.telling.is_empty();
            waits || self.samples.iter().any(|s| s.by == Some(*i))
        };
        holds!(self.untold.iter().all(left), "someone is to be told");
        let reported = |i: &Ticket| {
            let pending = self.interrupt.as_ref().is_some_and(|p| p.op == *i);
            !pending && *i <= self.ticket
        };
        holds!(self.untold.iter().all(reported), "an untold interrupt is no longer pending");
        let telling = !self.telling.is_empty() && self.can_be_interrupted();
        let now = self.untold.iter().any(|i| self.is_reporting(*i));
        holds!(implies(telling, now), "nobody was told of what is being reported");
        Ok(())
    }

    /// Whatever is not over waits for the policy, or for an input that must come.
    fn progress_holds(&self) -> Holds {
        let writes = self.writing.is_some();
        let due = match self.op {
            Op::None | Op::Context { .. } | Op::Call { .. } => true,
            Op::Dispatch { .. } => writes || self.calls.iter().any(|c| !c.ended),
            Op::Writing { .. } | Op::Reporting { .. } => writes,
        };
        holds!(due, "the operation in progress ends");
        let recovers = self.resume.as_ref().is_some_and(|resume| !resume.recovering.is_empty());
        holds!(implies(self.phase == Phase::Starting, writes || recovers), "the start ends");
        Ok(())
    }
}
