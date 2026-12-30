//! What whoever interrupts an agent is promised.

use std::collections::BTreeMap;
use std::sync::Arc;

use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Role;
use harness_core::StopReason;

use super::Checker;
use super::Life;
use super::is_elsewhere;
use crate::policy::REFUSED_PUSH;
use crate::policy::TRY;
use crate::world::Outcome;
use crate::world::Stopping;
use crate::world::What;
use crate::world::message;

/// What a run calls a wait through the `Cx` of a policy, which is no operation of its session.
const WAIT: &str = "wait";

/// An interrupt of an agent that ran. One that names a delivery the agent takes later comes when
/// that is taken.
struct Interrupt {
    begun: usize,
    /// Whether it came while its policy surely ran, and at the work it is for.
    sure: bool,
    /// Whether the work it is for was surely over.
    late: bool,
    ended: usize,
    note: Option<String>,
    /// Whether the agent was listed as waiting for input when it came.
    waiting: Option<bool>,
}

/// A call of the session by one of the simulator's own policies.
struct Op<'a> {
    call: &'static str,
    begun: usize,
    /// Where it returned or was dropped.
    ended: Option<usize>,
    error: Option<&'a Error>,
    dropped: bool,
}

impl Op<'_> {
    fn is_wait(&self) -> bool {
        matches!(self.call, "recv" | WAIT)
    }

    fn is_interrupted(&self) -> bool {
        matches!(self.error, Some(Error::Interrupted))
    }

    /// Whether it was under way at any time from `from` to `to`.
    fn overlaps(&self, from: usize, to: usize) -> bool {
        self.begun < to && self.ended.is_none_or(|ended| ended > from)
    }
}

/// Whether the work an interrupt finds serves the delivery it names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Serves {
    Now,
    /// It will once the delivery is taken, seen here.
    From(usize),
    /// It did, and is over.
    Over,
    Unsure,
}

type Found = Vec<(&'static str, String)>;

/// The operations an interrupt ends.
const ENDED: [&str; 6] = ["build_request", "call", "step", "sample", "append_reply", "dispatch"];

/// Where an operation first ended that may have had the report of the interrupt journaled at
/// `journaled`.
fn reported(ops: &[Op<'_>], journaled: usize) -> Option<usize> {
    let may = |op: &&Op<'_>| op.is_interrupted() || op.dropped || op.is_wait();
    ops.iter().filter(may).filter_map(|op| op.ended).filter(|ended| *ended > journaled).min()
}

impl Checker<'_> {
    pub(super) fn reported_interrupts(&mut self) {
        let mut found = Found::new();
        for life in self.sound() {
            let (Some(started), Some(ended)) = (life.started, life.ended) else { continue };
            let ops = self.ops(life);
            let interrupts = self.interrupts_of(life, &ops, started, ended);
            self.notes(life, &interrupts, &ops, &mut found);
            self.cut_off_replies(life, &ops, &mut found);
            if self.is_moves(life.agent) {
                self.next_op_reports(life, &interrupts, &ops, &mut found);
                self.ends_work(life, &interrupts, &ops, &mut found);
                self.interrupts_once(life, &interrupts, &ops, &mut found);
                self.waits(life, &interrupts, &ops, &mut found);
                self.stale(life, &interrupts, &ops, &mut found);
                self.journaled_by_return(life, &ops, &mut found);
                self.replies_asked(life, &ops, &mut found);
                self.first_ends(life, &ops, &mut found);
            } else {
                self.work_stops(life, &interrupts, &mut found);
            }
        }
        for (tag, detail) in found {
            let check = if tag == "reply-unasked" { "model" } else { "interrupt" };
            self.broke(check, tag, detail);
        }
    }

    /// The interrupts of `life`, whose policy ran from `started` to `ended`.
    fn interrupts_of(
        &self,
        life: &Life,
        ops: &[Op<'_>],
        started: usize,
        ended: usize,
    ) -> Vec<Interrupt> {
        let mut interrupts = Vec::new();
        // One can come as soon as the agent is being started, and until the end of its policy is
        // noted, a little after that is seen.
        let last = self.between(ended, self.w.seen.len());
        let last = last.take_while(|(at, _)| self.at(*at) == self.at(ended)).last();
        let last = last.map_or(ended, |(last, _)| last + 1);
        for (begun, what) in self.between(life.asked, last) {
            let What::Stopping { runtime, stop: Stopping::Interrupt(agent, note, of) } = what
            else {
                continue;
            };
            if *agent == life.agent && *runtime == life.runtime {
                let returned = self.stopped_at(begun);
                let returned = returned.unwrap_or(self.w.seen.len());
                let waiting =
                    self.between(returned, self.w.seen.len()).find_map(|(_, what)| match what {
                        What::Interrupted { stop, waiting, .. } if *stop == begun => Some(*waiting),
                        _ => None,
                    });
                let serves = of.map_or(Serves::Now, |of| self.serves_then(life, ops, of, begun));
                let (at, returned) = match serves {
                    Serves::From(taken) => (taken, taken),
                    _ => (begun, returned),
                };
                interrupts.push(Interrupt {
                    begun: at,
                    sure: at > started
                        && returned < ended
                        && matches!(serves, Serves::Now | Serves::From(_)),
                    late: serves == Serves::Over,
                    ended: returned,
                    note: note.as_ref().map(|note| message(note)),
                    waiting: waiting.flatten(),
                });
            }
        }
        interrupts
    }

    fn ops(&self, life: &Life) -> Vec<Op<'_>> {
        let end = life.ended.unwrap_or(life.to).max(life.from);
        let mut ops: Vec<Op<'_>> = Vec::new();
        let mut numbers: BTreeMap<u64, usize> = BTreeMap::new();
        for (i, what) in self.between(life.from, end) {
            let begins = |call| Op { call, begun: i, ended: None, error: None, dropped: false };
            let (op, error, dropped) = match what {
                What::Session { agent, call, op } if *agent == life.agent && *call != TRY => {
                    numbers.insert(*op, ops.len());
                    ops.push(begins(*call));
                    continue;
                }
                What::Awaiting { run, own: true, wait, .. } if Some(*run) == life.started => {
                    numbers.insert(*wait, ops.len());
                    ops.push(begins(WAIT));
                    continue;
                }
                What::SessionEnded { op, error, .. } => (op, error.as_ref(), false),
                What::SessionDropped { op, .. } => (op, None, true),
                What::Awaited { wait, result, .. } => match result {
                    Outcome::Ok(()) => (wait, None, false),
                    Outcome::Err(error) => (wait, Some(error), false),
                    Outcome::Dropped => (wait, None, true),
                },
                _ => continue,
            };
            if let Some(op) = numbers.get(op).map(|at| &mut ops[*at]) {
                (op.ended, op.error, op.dropped) = (Some(i), error, dropped);
            }
        }
        ops
    }

    /// Whether the work of `life` that an interrupt at `at` finds serves the delivery `of`. Only
    /// the policies of the simulator show when their work ends.
    fn serves_then(&self, life: &Life, ops: &[Op<'_>], of: DeliveryId, at: usize) -> Serves {
        let end = life.ended.unwrap_or(life.to).max(life.from);
        let taken = self.between(life.from, end).find_map(|(i, what)| match what {
            What::Took { agent, id, .. } => (*agent == life.agent && *id == of).then_some(i),
            _ => None,
        });
        let Some(taken) = taken.filter(|_| self.is_moves(life.agent)) else {
            return Serves::Unsure;
        };
        if taken > at {
            // It may have been taken just before the interrupt, which is seen a little later.
            let taking = |what: &What| {
                matches!(what, What::SessionEnded { agent, call: "recv", .. }
                    | What::Session { agent, call: TRY, .. } if *agent == life.agent)
            };
            let took = self.between(life.from, taken).filter(|(_, what)| taking(what)).last();
            let sure = took.is_some_and(|(took, _)| {
                self.stopped_at(at).is_some_and(|returned| returned < took)
            });
            return match took {
                Some((took, _)) if sure => Serves::From(took),
                _ => Serves::Unsure,
            };
        }
        let since = || ops.iter().filter(|op| op.ended.is_none_or(|ended| ended > taken));
        // Beside an operation a wait ends no work.
        let beside = |wait: &Op<'_>| {
            let runs = |op: &Op<'_>| {
                let until = wait.ended.unwrap_or(at).min(at);
                !op.is_wait()
                    && op.begun < wait.begun
                    && op.ended.is_none_or(|ended| self.at(ended) > self.at(until))
            };
            ops.iter().any(runs)
        };
        let ends = |op: &Op<'_>| op.is_wait() && !beside(op) || op.is_interrupted();
        // One may have been reported to nobody.
        let interrupted = self.journaled_interrupts(life);
        let interrupted = interrupted.into_iter().any(|journaled| (taken..at).contains(&journaled));
        if !interrupted && !since().any(|op| ends(op) && op.begun < at) {
            return Serves::Now;
        }
        // Beside an operation a wait ends no work.
        let over = since().any(|op| {
            let alone = |at| !ops.iter().any(|op| !op.is_wait() && op.overlaps(at, at + 1));
            let waited = op.is_wait() && op.begun > taken && alone(op.begun);
            (waited || op.is_interrupted()) && op.ended.is_some_and(|ended| ended < at)
        });
        if over { Serves::Over } else { Serves::Unsure }
    }

    /// Whether the interrupt seen at `at`, if it was for one delivery, surely came at the work
    /// that serves it.
    pub(super) fn is_for_its_work(&self, life: &Life, of: Option<DeliveryId>, at: usize) -> bool {
        of.is_none_or(|of| self.serves_then(life, &self.ops(life), of, at) == Serves::Now)
    }

    /// Whether something else than an interrupt may have ended the work of `life` before `at`: a
    /// stop, or a write that failed.
    fn is_over(&self, life: &Life, at: usize) -> bool {
        self.is_stopped(life, at) || life.failure.is_some_and(|failure| failure < at)
    }

    /// Whether `interrupt` surely found work in progress, which nothing dropped before `until`.
    fn stops_work(&self, life: &Life, it: &Interrupt, ops: &[Op<'_>], until: usize) -> bool {
        if !it.sure {
            return false;
        }
        if self.is_moves(life.agent) {
            let goes_on =
                |op: &Op<'_>| op.ended.is_none_or(|ended| self.at(ended) > self.at(until));
            return ops.iter().any(|op| goes_on(op) && self.runs_at(life, op, it.begun))
                || !ops.iter().any(|op| op.is_wait() && op.overlaps(it.begun, until))
                    && self.works(life, ops, it.begun);
        }
        it.waiting == Some(false) && !self.serves(life.agent)
    }

    /// Whether the policy of `life`, one of the simulator's own, surely had work at `at`, when it
    /// does not wait for input. Work begins with a delivery it takes or with the first operation
    /// after a wait.
    fn works(&self, life: &Life, ops: &[Op<'_>], at: usize) -> bool {
        let waits = ops.iter().filter(|op| op.is_wait() && op.begun < at);
        let Some(over) = waits.filter_map(|op| op.ended).max() else { return true };
        // Nothing comes any more, so it does not wait.
        let closed = |op: &Op<'_>| {
            op.is_wait() && op.ended == Some(over) && matches!(op.error, Some(Error::Closed))
        };
        if ops.iter().any(closed) {
            return true;
        }
        let took = |op: &Op<'_>| {
            op.call == "recv" && op.ended == Some(over) && op.error.is_none() && !op.dropped
        };
        ops.iter().any(|op| {
            // A push that is refused at once begins nothing.
            let begins = !op.is_wait() && op.call != REFUSED_PUSH && op.begun < at;
            // One that ended is seen to a little later, maybe once such a wait has returned.
            let goes_on =
                op.begun > over || op.ended.is_none_or(|ended| self.at(ended) > self.at(over));
            // An operation begins some time after it is seen to.
            let begun =
                op.ended.is_some_and(|ended| ended < at) || self.shows_work(life, op.begun, at);
            took(op) || begins && goes_on && begun
        })
    }

    /// The appends of `life` that journal an interrupt.
    fn journaled_interrupts(&self, life: &Life) -> Vec<usize> {
        let journaled = self.appends_of(life).filter(|(_, append)| {
            append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)))
        });
        journaled.map(|(at, _)| at).collect()
    }

    /// Whether `it` may have come while the interrupt before it was journaled and still to be
    /// reported, when a further one does nothing.
    fn comes_beside_a_report(&self, life: &Life, it: &Interrupt, ops: &[Op<'_>]) -> bool {
        let journaled = self.journaled_interrupts(life);
        let last = journaled.into_iter().filter(|at| *at < it.ended).max();
        last.is_some_and(|last| reported(ops, last).is_none_or(|reported| reported > it.begun))
    }

    /// An operation begun after a write failed says that, whatever else ended it, and one begun
    /// after a stop does not say that it was interrupted.
    fn first_ends(&self, life: &Life, ops: &[Op<'_>], found: &mut Found) {
        let failed = life.failure.and_then(|failure| self.appends[&failure].done);
        for op in ops {
            let Some(error) = op.error else { continue };
            let after = |at: usize| self.at(at) < self.at(op.begun);
            let failed = failed.is_some_and(|(failed, _)| after(failed));
            let stopped = self
                .stops(life, op.begun)
                .iter()
                .any(|(begun, done, _)| *begun > life.from && done.is_some_and(after));
            let wrong = match error {
                Error::Interrupted => failed || stopped,
                Error::Cancelled | Error::Closed => failed,
                _ => false,
            };
            if wrong {
                let detail = format!(
                    "{}: the {} at #{} fails with `{error}`, and {} came first",
                    self.name(life.agent),
                    op.call,
                    op.begun,
                    if failed { "a failed write" } else { "a stop" }
                );
                found.push(("outranked", detail));
            }
        }
    }

    /// The first session call that needs the model or a tool after an interrupt of work in progress
    /// reports it.
    fn next_op_reports(
        &self,
        life: &Life,
        interrupts: &[Interrupt],
        ops: &[Op<'_>],
        found: &mut Found,
    ) {
        let journaled = |from, to| {
            self.appends_of(life).any(|(at, append)| {
                (from..to).contains(&at)
                    && append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)))
            })
        };
        for it in interrupts {
            if !self.stops_work(life, it, ops, it.ended)
                || self.comes_beside_a_report(life, it, ops)
            {
                continue;
            }
            let (mut dropped, mut left) = (false, false);
            for op in ops {
                let Some(ended) = op.ended else { break };
                // It may have come before that report, of an interrupt it then did not add to.
                if op.is_interrupted() && ended > it.begun {
                    break;
                }
                // An operation that the policy dropped may have had the report, and the write of
                // that may be made only later. While its own write is in progress nobody has it.
                if op.dropped && !op.is_wait() {
                    dropped |= ended > it.begun && !self.writing(life, ended);
                    left |= ended > it.begun;
                    continue;
                }
                let by = if op.is_wait() { ended } else { usize::MAX };
                if op.dropped || dropped || left && journaled(it.begun, by) {
                    break;
                }
                if ended < it.ended {
                    continue;
                }
                if self.is_over(life, ended) {
                    break;
                }
                let runs_tool = || {
                    self.between(op.begun, ended).any(|(_, what)| {
                        matches!(what, What::ToolStarted { agent, invoked: false, .. }
                            if *agent == life.agent)
                    })
                };
                let beside = |other: &Op<'_>| !other.is_wait() && other.overlaps(op.begun, ended);
                let must_report = match op.call {
                    "recv" | WAIT => {
                        let mut closed =
                            self.closes(life.agent, (life.phase, life.runtime), op.begun);
                        let closed = closed.any(|(begun, done)| {
                            life.started.is_some_and(|started| begun > started)
                                && done.is_some_and(|done| done < op.begun)
                        });
                        if op.begun < it.ended || !closed {
                            break;
                        }
                        // Beside an operation it ends no work, and says nothing of an interrupt.
                        !ops.iter().any(beside)
                    }
                    "build_request" | "call" | "append_reply" | "step" | "sample" => {
                        !matches!(op.error, Some(Error::UnansweredToolUses(_)))
                    }
                    "dispatch" => runs_tool(),
                    _ => false,
                };
                // An operation begins some time after it is seen to, and a wait before that
                // forgets the interrupt.
                let forgotten = ops.iter().any(|wait| {
                    wait.is_wait()
                        && !op.is_wait()
                        && (op.begun..ended).contains(&wait.begun)
                        && self.at(wait.begun) == self.at(op.begun)
                        && !self.shows_work(life, op.begun, wait.begun)
                });
                if op.begun > it.ended && must_report && !forgotten {
                    let drained = |wait: &&Op<'_>| {
                        wait.is_wait()
                            && matches!(wait.error, Some(Error::Closed))
                            && wait.ended.is_some_and(|ended| ended < it.begun)
                    };
                    let tag = match op.is_wait() {
                        true => "ignored-by-wait",
                        false if ops.iter().any(|op| drained(&op)) => "ignored-once-closed",
                        false => "ignored",
                    };
                    let detail = format!(
                        "{}: the interrupt at #{} is not reported by the {} at #{}",
                        self.name(life.agent),
                        it.begun,
                        op.call,
                        op.begun
                    );
                    found.push((tag, detail));
                    break;
                }
            }
        }
    }

    /// Whether a write of a message is in progress at `at`. An operation is not settled until its
    /// own is durable; a record holds nothing up.
    fn writing(&self, life: &Life, at: usize) -> bool {
        let message = |e: &Arc<Event>| matches!(&**e, Event::MessageAppended(_));
        self.appends_of(life).any(|(asked, append)| {
            asked < at
                && append.events.iter().any(message)
                && append.done.is_none_or(|(done, _)| self.at(done) > self.at(at))
        })
    }

    /// An operation fails with the interrupt that came while it called the model, updated the
    /// context or ran a tool, or before it did, whatever the policy does beside it. One that only
    /// waits for its last write completes.
    fn ends_work(&self, life: &Life, interrupts: &[Interrupt], ops: &[Op<'_>], found: &mut Found) {
        for it in interrupts {
            if !it.sure || self.comes_beside_a_report(life, it, ops) {
                continue;
            }
            for op in ops.iter().filter(|op| self.runs_at(life, op, it.begun)) {
                let Some(ended) = op.ended.filter(|ended| *ended > it.ended) else { continue };
                if op.dropped
                    || op.is_interrupted()
                    || self.is_over(life, ended)
                    || !self.has_work(life, op, it, self.work_of(life, op, ops, ended))
                {
                    continue;
                }
                let detail = format!(
                    "{}: the interrupt at #{} did not end the {} at #{}, which ended at #{ended} \
                     with {:?}",
                    self.name(life.agent),
                    it.begun,
                    op.call,
                    op.begun,
                    op.error
                );
                found.push(("goes-on", detail));
            }
        }
    }

    /// Where the last of what `op` of `life`, which ended at `ended`, does itself is seen to begin
    /// at the latest: samples run together, and each calls the model as soon as it begins.
    fn work_of(&self, life: &Life, op: &Op<'_>, ops: &[Op<'_>], ended: usize) -> usize {
        if op.call != "sample" {
            return ended;
        }
        let calls =
            |what: &What| matches!(what, What::LayerStarted { agent, .. } if *agent == life.agent);
        let called = self.between(op.begun, ended).find(|(_, what)| calls(what));
        let called = called.map_or(op.begun, |(called, _)| called + 1);
        let others = ops.iter().any(|other| (op.begun + 1..called).contains(&other.begun));
        if others { op.begun } else { called }
    }

    /// Whether `op` of `life` had something to cut off when `it` came, or began it later but
    /// before `ended`.
    fn has_work(&self, life: &Life, op: &Op<'_>, it: &Interrupt, ended: usize) -> bool {
        let ended_by = |call: u64, by: usize| {
            self.between(op.begun, by).any(|(_, what)| {
                matches!(what, What::LayerEnded { call: c, .. } | What::ToolEnded { call: c, .. }
                    if *c == call)
            })
        };
        self.between(op.begun, ended).any(|(i, what)| match what {
            What::ContextUpdate { agent } => *agent == life.agent && i > it.ended,
            What::LayerStarted { agent, call }
            | What::ToolStarted { agent, call, invoked: false, .. } => {
                *agent == life.agent && (i > it.ended || i < it.begun && !ended_by(*call, it.ended))
            }
            _ => false,
        })
    }

    /// Whether `op`, one an interrupt ends, was surely in progress at `at`.
    fn runs_at(&self, life: &Life, op: &Op<'_>, at: usize) -> bool {
        ENDED.contains(&op.call)
            && op.begun < at
            && op.ended.is_none_or(|ended| ended > at)
            && (self.at(op.begun) < self.at(at) || self.shows_work(life, op.begun, at))
    }

    /// Whether anything seen from `from` to `to` shows that an operation of `life` has begun.
    fn shows_work(&self, life: &Life, from: usize, to: usize) -> bool {
        self.between(from, to).any(|(_, what)| match what {
            What::ContextUpdate { agent }
            | What::LayerStarted { agent, .. }
            | What::ToolStarted { agent, .. }
            | What::ModelCall { agent, .. } => *agent == life.agent,
            _ => false,
        })
    }

    /// An interrupt of work that is interrupted, and not yet reported to be, does nothing.
    fn interrupts_once(
        &self,
        life: &Life,
        interrupts: &[Interrupt],
        ops: &[Op<'_>],
        found: &mut Found,
    ) {
        let mut before = life.from;
        for pair in self.journaled_interrupts(life).windows(2) {
            let (first, second) = (pair[0], pair[1]);
            // What it reports came since the one before.
            let came = interrupts.iter().map(|it| it.begun).filter(|begun| *begun > before);
            let came = came.min().unwrap_or(before);
            before = first;
            // Everyone to be told may have been dropped by then. One begun since may not be told.
            let tells = |op: &&Op<'_>| op.is_wait() || ENDED.contains(&op.call);
            let dropped = ops.iter().filter(tells).filter(|op| op.dropped);
            let dropped = dropped.filter_map(|op| op.ended);
            let dropped = dropped.filter(|ended| came < *ended && *ended < first);
            // An operation begun once none was left is of the work that follows.
            let none_left = |dropped: &usize| {
                let mut told = ops.iter().filter(tells);
                !told.any(|op| op.begun < *dropped && op.ended.is_none_or(|ended| ended > *dropped))
            };
            let dropped = dropped.clone().filter(none_left).min().or(dropped.max());
            let told = ops.iter().filter(tells).any(|op| {
                op.overlaps(first, first + 1) && dropped.is_none_or(|dropped| op.begun < dropped)
            });
            let reported = if told { reported(ops, first) } else { dropped.or(Some(first)) };
            let reported = reported.filter(|reported| *reported < second);
            let Some(reported) = reported else { continue };
            // That it was told of is seen a little later.
            let told = self.appends[&first].done.map_or(reported, |(done, _)| done);
            let since = |it: &Interrupt| {
                let after = it.ended > reported
                    || it.ended > told && self.at(it.ended) == self.at(reported);
                it.begun < second && !it.late && (after || !it.sure)
            };
            if !interrupts.iter().any(since) {
                let detail = format!(
                    "{}: append #{second} journals an interrupt, and all came before #{reported} \
                     reported the one before",
                    self.name(life.agent)
                );
                let last = interrupts.iter().filter(|it| it.begun < second);
                let late = last.max_by_key(|it| it.begun).is_some_and(|it| it.late);
                found.push((if late { "again-for-delivery" } else { "again" }, detail));
            }
        }
    }

    /// A wait for input is interrupted only once the inbox is closed, and an agent is listed as
    /// waiting while it waits and only then.
    fn waits(&self, life: &Life, interrupts: &[Interrupt], ops: &[Op<'_>], found: &mut Found) {
        let name = self.name(life.agent);
        for op in ops.iter().filter(|op| op.is_wait() && op.is_interrupted()) {
            let Some(ended) = op.ended else { continue };
            let closed =
                self.closes(life.agent, (life.phase, life.runtime), ended).next().is_some();
            if !closed && !self.is_stopped(life, ended) {
                let detail = format!(
                    "{name}: an interrupt ended its wait for input at #{ended}, with its inbox open"
                );
                found.push(("of-a-wait", detail));
            }
        }
        for it in interrupts.iter().filter(|it| it.sure) {
            let Some(waiting) = it.waiting else { continue };
            let waits = |op: &&Op<'_>| {
                op.is_wait()
                    && self.at(op.begun) < self.at(it.begun)
                    && op.ended.is_none_or(|ended| self.at(ended) > self.at(it.ended))
                    && !self.between(op.begun, it.ended).any(|(_, what)| {
                        // Something to receive ends it too.
                        matches!(what, What::Sending { to, .. } | What::Requesting { to, .. }
                            if *to == life.agent)
                    })
            };
            // Beside an operation it waits, and has work. One is dropped just after that is seen.
            let works = |op: &&Op<'_>| {
                let just = |ended| op.dropped && self.at(ended) == self.at(it.begun);
                !op.is_wait() && (op.overlaps(it.begun, it.ended) || op.ended.is_some_and(just))
            };
            // A wait is over once the inbox is closed, whenever its policy learns of it.
            let closed =
                self.closes(life.agent, (life.phase, life.runtime), it.ended).next().is_some();
            let sure =
                !closed && ops.iter().any(|op| waits(&op)) && !ops.iter().any(|op| works(&op));
            // It was asked just before the interrupt, and again just after.
            let maybe = ops.iter().any(|op| {
                op.is_wait()
                    && self.at(op.begun) <= self.at(it.ended)
                    && op.ended.is_none_or(|ended| self.at(ended) >= self.at(it.begun))
            });
            if sure && !waiting && !self.is_stopped(life, it.ended) || waiting && !maybe {
                let detail =
                    format!("{name} is listed as waiting for input at #{}: {waiting}", it.begun);
                found.push(("waiting", detail));
            }
        }
    }

    /// A wait for input with the inbox open drops an interrupt that nothing reported before it.
    fn stale(&self, life: &Life, interrupts: &[Interrupt], ops: &[Op<'_>], found: &mut Found) {
        for op in ops.iter().filter(|op| op.is_interrupted()) {
            let Some(ended) = op.ended.filter(|ended| !self.is_stopped(life, *ended)) else {
                continue;
            };
            let waited = ops.iter().rfind(|wait| {
                wait.is_wait()
                    && wait.begun < op.begun
                    && wait.ended.is_some_and(|over| {
                        // Beside an operation it ends no work.
                        // One that was dropped is settled a little later.
                        let beside = |op: &Op<'_>| {
                            !op.is_wait()
                                && (op.overlaps(wait.begun, over)
                                    || op.dropped
                                        && op.ended.is_some_and(|ended| {
                                            self.at(ended) == self.at(wait.begun)
                                                || self.writing(life, ended)
                                        }))
                        };
                        over < op.begun && !ops.iter().any(beside)
                    })
                    && self
                        .closes(life.agent, (life.phase, life.runtime), wait.begun + 1)
                        .next()
                        .is_none()
            });
            let Some(waited) = waited else { continue };
            // The wait begins some time after it is seen to.
            if !interrupts.iter().any(|it| it.ended > waited.begun && it.begun < ended) {
                let detail = format!(
                    "{}: the {} at #{} reports an interrupt from before the wait at #{}",
                    self.name(life.agent),
                    op.call,
                    op.begun,
                    waited.begun
                );
                found.push(("stale", detail));
            }
        }
    }

    /// Only `call`, `append_reply` and `step` append a reply: one if it returns, and if it fails
    /// none but the one an interrupt cut off.
    fn replies_asked(&self, life: &Life, ops: &[Op<'_>], found: &mut Found) {
        let replies: Vec<(usize, &StopReason, bool)> = self
            .appends_of(life)
            .flat_map(|(at, append)| append.events.iter().map(move |event| (at, &**event)))
            .filter_map(|(at, event)| match event {
                Event::MessageAppended(m) => {
                    m.stop.as_ref().map(|stop| (at, stop, is_elsewhere(&m.message)))
                }
                _ => None,
            })
            .collect();
        let calls = || ops.iter().filter(|op| matches!(op.call, "call" | "append_reply" | "step"));
        let within = |op: &Op<'_>, at: usize| {
            // The reply of a dropped call may be journaled until the next operation goes on.
            let next = || {
                // A push that is refused at once begins none.
                let after = ops.iter().filter(|next| {
                    !next.is_wait()
                        && next.begun > op.begun
                        && !next.dropped
                        && next.call != REFUSED_PUSH
                });
                after.filter_map(|next| next.ended).min()
            };
            let end = if op.dropped { next() } else { op.ended };
            op.begun < at && end.is_none_or(|end| at < end)
        };
        let name = self.name(life.agent);
        let fails = life.failure.unwrap_or(usize::MAX);
        for (at, stop, _) in replies.iter().filter(|(at, ..)| *at < fails) {
            if !calls().any(|op| within(op, *at)) {
                let detail =
                    format!("{name}: append #{at} holds a reply, {stop:?}, no call asked for");
                found.push(("reply-unasked", detail));
            }
        }
        for op in calls().filter(|op| !op.dropped) {
            let Some(ended) = op.ended.filter(|ended| *ended < fails) else { continue };
            // The one a dropped call left may be journaled at the start of the next.
            let elsewhere = op.call == "append_reply";
            let mine = || replies.iter().filter(|(at, _, of)| within(op, *at) && *of == elsewhere);
            let left = calls().filter(|before| {
                before.dropped
                    && before.begun < op.begun
                    && (before.call == "append_reply") == elsewhere
                    && !replies.iter().any(|(at, ..)| (before.begun..op.begun).contains(at))
            });
            let (own, left) = (mine().count(), left.count());
            let whole = left > 0 || mine().all(|(_, s, _)| **s != StopReason::Interrupted);
            let good = match op.error {
                None => (1..=1 + left).contains(&own) && whole,
                Some(Error::Interrupted) => own <= usize::from(!elsewhere) + left,
                // The dispatch of a step can fail once its reply is there.
                Some(_) if op.call == "step" => whole,
                Some(_) => own <= left,
            };
            if !good {
                let detail = format!(
                    "{name}: the {} at #{} ended at #{ended} with {:?}, and appended {:?}",
                    op.call,
                    op.begun,
                    op.error,
                    replies.iter().filter(|(at, ..)| within(op, *at)).collect::<Vec<_>>()
                );
                found.push(("reply-unasked", detail));
            }
        }
    }

    /// Whatever reports an interrupt does so once it is journaled, whether it had begun before the
    /// interrupt or just after.
    fn journaled_by_return(&self, life: &Life, ops: &[Op<'_>], found: &mut Found) {
        for op in ops.iter().filter(|op| op.is_interrupted()) {
            let Some(ended) = op.ended else { continue };
            let journaled = self.appends_of(life).any(|(_, append)| {
                append.done.is_some_and(|(done, ok)| ok && op.begun < done && done < ended)
                    && append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)))
            });
            if !journaled {
                let detail = format!(
                    "{}: the {} at #{} reports an interrupt that was not journaled meanwhile",
                    self.name(life.agent),
                    op.call,
                    op.begun
                );
                found.push(("late", detail));
            }
        }
    }

    /// An interrupt that cuts off a call of a policy which is not the simulator's own is journaled
    /// before its next model call, and a policy that never waits for input starts nothing after
    /// one without reporting it.
    fn work_stops(&self, life: &Life, interrupts: &[Interrupt], found: &mut Found) {
        for it in interrupts.iter().filter(|it| it.sure && it.waiting == Some(false)) {
            let end = life.ended.unwrap_or(life.to);
            let is_mine = |what: &What| {
                matches!(what, What::LayerStarted { agent, .. }
                    | What::ToolStarted { agent, invoked: false, .. } if *agent == life.agent)
            };
            let cut = self.between(it.ended, end).find(|(_, what)| match what {
                What::LayerEnded { call, returned: false }
                | What::ToolEnded { call, result: None, .. } => {
                    self.between(life.from, it.begun).any(|(_, what)| match what {
                        What::LayerStarted { call: c, .. }
                        | What::ToolStarted { call: c, invoked: false, .. } => {
                            c == call && is_mine(what)
                        }
                        _ => false,
                    })
                }
                _ => false,
            });
            let next = self.between(it.ended, end).find(|(i, what)| {
                self.at(*i) > self.at(it.ended) && is_mine(what)
                    || matches!(what, What::ContextUpdate { agent } if *agent == life.agent)
            });
            let next = next.map(|(i, _)| i);
            let until = match (cut, next) {
                (Some((cut, _)), _) if !self.is_over(life, cut + 1) => {
                    next.or(life.finish).unwrap_or(end)
                }
                (_, Some(next))
                    if !self.serves(life.agent) && self.at(next) > self.at(it.ended) =>
                {
                    next
                }
                _ => continue,
            };
            let journaled = self.appends_of(life).any(|(at, append)| {
                at > it.begun
                    && at < until
                    && append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)))
            });
            if !journaled && !self.is_over(life, until) {
                let detail = format!(
                    "{}: the interrupt at #{} is not journaled by #{until}",
                    self.name(life.agent),
                    it.begun
                );
                found.push(("unjournaled", detail));
            }
        }
    }

    /// The note an interrupt is journaled with is that of the interrupt which stopped the work, and
    /// the event says whether there is one.
    fn notes(&self, life: &Life, interrupts: &[Interrupt], ops: &[Op<'_>], found: &mut Found) {
        let name = self.name(life.agent);
        let mut used = Vec::new();
        let mut journaled = Vec::new();
        for (at, append) in self.appends_of(life) {
            for (n, event) in append.events.iter().enumerate() {
                let Event::AgentInterrupted(interrupted) = &**event else { continue };
                let before = n.checked_sub(1).map(|before| &*append.events[before]);
                let note = before.and_then(|before| match before {
                    Event::MessageAppended(m)
                        if m.message.role == Role::User && m.stop.is_none() =>
                    {
                        Some(message(&m.message))
                    }
                    _ => None,
                });
                if interrupted.note != note.is_some() {
                    let detail = format!(
                        "{name}: append #{at} journals an interrupt with note {}, after {note:?}",
                        interrupted.note
                    );
                    found.push(("note-flag", detail));
                }
                let mut earlier = interrupts.iter().filter(|it| it.begun < at);
                let of = match &note {
                    Some(note) => earlier.find(|it| it.note.as_ref() == Some(note)),
                    None => earlier.clone().find(|it| it.note.is_none() && !it.late),
                };
                match of {
                    None if earlier.next().is_none() && note.is_none() => {}
                    None if note.is_none() && self.is_stopped(life, at) => {
                        let detail =
                            format!("{name}: append #{at} journals an interrupt nobody made");
                        found.push(("by-nobody", detail));
                    }
                    None => {
                        let detail =
                            format!("{name}: no interrupt before append #{at} had note {note:?}");
                        found.push(("note", detail));
                    }
                    Some(of) if of.late => {
                        let detail = format!(
                            "{name}: append #{at} holds the note of the interrupt at #{}, whose \
                             work was over",
                            of.begun
                        );
                        found.push(("of-ended-work", detail));
                    }
                    Some(of) if note.is_some() => {
                        if used.contains(&of.begun) {
                            let detail = format!("{name}: append #{at} repeats note {note:?}");
                            found.push(("note", detail));
                        }
                        used.push(of.begun);
                        let first = interrupts.iter().find(|it| {
                            it.ended < of.begun
                                && self.stops_work(life, it, ops, at)
                                && !self.comes_beside_a_report(life, it, ops)
                                && !journaled.iter().any(|journaled| *journaled > it.begun)
                        });
                        if let Some(first) = first {
                            let detail = format!(
                                "{name}: append #{at} holds the note of the interrupt at #{}, and \
                                 the one at #{} came first",
                                of.begun, first.begun
                            );
                            found.push(("later-note", detail));
                        }
                    }
                    Some(_) => {}
                }
                journaled.push(at);
            }
        }
    }

    /// A model call an interrupt cut off keeps the text it had streamed.
    fn cut_off_replies(&self, life: &Life, ops: &[Op<'_>], found: &mut Found) {
        let is_interrupt =
            |event: &std::sync::Arc<Event>| matches!(&**event, Event::AgentInterrupted(_));
        for (at, append) in self.appends_of(life) {
            if !append.events.iter().any(is_interrupt) {
                continue;
            }
            let calls = |op: &Op<'_>| matches!(op.call, "call" | "step") && op.overlaps(at, at + 1);
            let is_cut = |event: &&std::sync::Arc<Event>| {
                matches!(&***event, Event::MessageAppended(m)
                    if m.stop == Some(StopReason::Interrupted))
            };
            // The call may have been dropped by then.
            let cut = append.events.iter().find(is_cut);
            if self.is_moves(life.agent) && !ops.iter().any(calls) && cut.is_none() {
                continue;
            }
            if let Some(Event::MessageAppended(m)) = cut.map(|event| &**event)
                && m.message.text().trim().is_empty()
            {
                let detail = format!("{}: append #{at} keeps no text", self.name(life.agent));
                found.push(("empty-reply", detail));
            }
            let Some((layer, call)) = self
                .between(life.from, at)
                .filter_map(|(i, what)| match what {
                    What::LayerStarted { agent, call } if *agent == life.agent => Some((i, *call)),
                    _ => None,
                })
                .last()
            else {
                continue;
            };
            let within = || self.between(layer, at);
            let asked =
                |what: &What| matches!(what, What::ModelCall { agent, .. } if *agent == life.agent);
            let cut = |what: &What| matches!(what, What::LayerEnded { call: c, returned: false } if *c == call);
            let since = |what: &What| match what {
                What::ToolStarted { agent, .. } => *agent == life.agent,
                What::Append { agent, events, .. } => {
                    let ends = |e: &Arc<Event>| matches!(**e, Event::AgentInterrupted(_));
                    *agent == life.agent && events.iter().any(ends)
                }
                _ => false,
            };
            if !within().any(|(_, what)| asked(what))
                || !within().any(|(_, what)| cut(what))
                || within().any(|(_, what)| since(what))
            {
                continue;
            }
            let pieces: Vec<&str> = within()
                .filter_map(|(_, what)| match what {
                    What::Streamed { agent, text } if *agent == life.agent => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let reply = append.events.iter().find_map(|event| match &**event {
                Event::MessageAppended(m) if m.stop == Some(StopReason::Interrupted) => {
                    Some(m.message.text())
                }
                _ => None,
            });
            // The call can be stopped before it reads the last piece.
            let whole = pieces.concat();
            let but_last = pieces[..pieces.len().saturating_sub(1)].concat();
            let reply = reply.unwrap_or_default();
            if reply != whole && reply != but_last {
                let detail = format!(
                    "{}: append #{at} keeps `{reply}` of the streamed {pieces:?}",
                    self.name(life.agent)
                );
                found.push(("streamed", detail));
            }
        }
    }
}
