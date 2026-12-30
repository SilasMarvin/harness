//! Writes, and the end of the agent.

use super::Op;
use super::Phase;
use super::State;
use super::Then;
use super::Write;
use super::Writing;
use super::after_all;
use super::agent;
use super::drain;
use super::one;
use super::tell;
use crate::ids::Ticket;
use crate::ids::without;
use crate::io::Effect;
use crate::io::Error;
use crate::io::Item;
use crate::io::Outcome;
use crate::io::Reply;
use crate::io::Request;
use crate::io::Source;
use crate::rules::Cause;
use crate::rules::Entry;

impl State {
    pub(super) fn enqueue(&mut self, items: Vec<Item>, then: Then) {
        self.queue.push(Write { items, then });
    }

    pub(super) fn record(&mut self, op: Ticket, out: &mut Vec<Effect>) {
        if !matches!(self.phase, Phase::Running | Phase::Finishing) {
            tell(out, op, Err(Error::Closed));
        } else if self.failed {
            tell(out, op, Err(Error::Journal));
        } else {
            let items = one(Item { entry: Entry::Record, source: Source::Given(op) });
            self.enqueue(items, Then::Recorded { op });
        }
    }

    /// Do what the input made possible, then what a lost write made possible.
    pub(super) fn settle(&mut self, out: &mut Vec<Effect>) {
        self.advance(out);
        if !self.write_next(out) {
            self.advance(out);
            self.write_next(out);
        }
    }

    /// Take every step that waits for nothing.
    pub(super) fn advance(&mut self, out: &mut Vec<Effect>) {
        self.finish_resume();
        self.dispatch(out);
        self.forget_untold();
        self.report_to_waits();
        self.begin_pending(out);
        if !self.is_engaged() && self.waits_for_input() && !self.keeps_interrupt() {
            self.rest(out);
        }
        if self.phase == Phase::Finishing && self.children_closed && matches!(self.op, Op::None) {
            self.finish();
        }
    }

    /// Begin the operations that can, in order.
    pub(super) fn begin_pending(&mut self, out: &mut Vec<Effect>) {
        for next in drain(&mut self.pending) {
            let free = matches!(self.op, Op::None)
                && (self.samples.is_empty() || matches!(next.request, Request::Sample));
            if !free || !self.pending.is_empty() {
                self.pending.push(next);
            } else if !next.dropped {
                self.begin(next.op, next.request, out);
            } else if !self.failed {
                self.abandon(next.op);
                self.dispatch(out);
            }
        }
    }

    /// Hand the journal the oldest queued write, if it is idle. False if the write breaks a rule,
    /// which counts as a failed one: the journal never sees it.
    pub(super) fn write_next(&mut self, out: &mut Vec<Effect>) -> bool {
        if self.writing.is_some() {
            return true;
        }
        let mut next = None;
        for write in drain(&mut self.queue) {
            if next.is_none() {
                next = Some(write);
            } else {
                self.queue.push(write);
            }
        }
        let Some(write) = next else { return true };
        match after_all(&self.history, &write.items) {
            Ok(after) => {
                self.writing = Some(Writing { after, then: write.then });
                out.push(Effect::Write(write.items));
                true
            }
            Err(_) => {
                self.lose(write.then, out);
                false
            }
        }
    }

    pub(super) fn durable(&mut self, out: &mut Vec<Effect>) {
        let Some(writing) = self.writing.take() else { return };
        self.history = writing.after;
        match writing.then {
            Then::Spawned { op } | Then::Resumed { op } => self.run(op, out),
            Then::Done { op, reply, landed } => {
                let landed = landed && !self.history.open().is_empty();
                if self.dropped && landed {
                    self.abandon(op);
                } else {
                    self.end(op, reply, out);
                    if landed {
                        self.landed = Some(op);
                    }
                }
            }
            Then::Sampled { op } => self.end_sample(op, Ok(Outcome::Completed), out),
            Then::Recorded { op } => tell(out, op, Ok(Outcome::Completed)),
            Then::Call { call, tell: op } => {
                if let Some(op) = op {
                    tell(out, op, Ok(Outcome::Completed));
                }
                self.wrote_for_call(call);
            }
            Then::Reported { interrupt } => {
                tell(out, interrupt, Ok(Outcome::Reported));
                if !self.telling.is_empty() {
                    self.untold = without(&self.untold, interrupt);
                }
                self.end_report(Error::Interrupted, out);
            }
            Then::Finished => self.over(true, out),
        }
    }

    /// Reply to a sample, unless its future was dropped.
    pub(super) fn end_sample(&mut self, op: Ticket, reply: Reply, out: &mut Vec<Effect>) {
        if self.remove_sample(op).is_some() {
            tell(out, op, reply);
        }
    }

    pub(super) fn end_report(&mut self, error: Error, out: &mut Vec<Effect>) {
        self.op = Op::None;
        for op in self.telling.iter() {
            tell(out, *op, Err(error));
        }
        self.telling = Vec::new();
    }

    pub(super) fn write_failed(&mut self, refused: bool, out: &mut Vec<Effect>) {
        let Some(writing) = self.writing.take() else { return };
        let refusal = match writing.then {
            Then::Spawned { op } if refused => Some((op, Error::AlreadyJournaled)),
            Then::Resumed { op } if refused => Some((op, Error::Stale)),
            _ => None,
        };
        if let Some((op, error)) = refusal {
            tell(out, op, Err(error));
            self.over(false, out);
        } else {
            self.lose(writing.then, out);
        }
    }

    /// A write failed, and may be durable nevertheless. The journal may not match the history, so
    /// nothing more is written but the finish, and not even that for a resume. If its write is not
    /// durable, another runtime may have resumed the agent, whose journal would take the finish.
    /// Without one the agent stays open, and can be resumed whether the write is durable or not.
    pub(super) fn lose(&mut self, then: Then, out: &mut Vec<Effect>) {
        self.failed = true;
        match then {
            Then::Finished => {
                self.over(false, out);
                return;
            }
            Then::Resumed { op } => {
                tell(out, op, Err(Error::Journal));
                self.over(false, out);
                return;
            }
            Then::Spawned { op } => {
                tell(out, op, Err(Error::Journal));
                self.phase = Phase::Closing;
            }
            _ => self.unwritten(then, out),
        }
        for write in drain(&mut self.queue) {
            self.unwritten(write.then, out);
        }
        self.abort(Cause::Cancelled, out);
        self.forget_interrupts(out);
        self.end_waits(Error::Journal, out);
        if self.phase == Phase::Closing {
            self.finish();
        }
    }

    /// End what waited for a write that will not be made.
    pub(super) fn unwritten(&mut self, then: Then, out: &mut Vec<Effect>) {
        match then {
            Then::Done { op, .. } => self.end(op, Err(Error::Journal), out),
            Then::Sampled { op } => self.end_sample(op, Err(Error::Journal), out),
            Then::Recorded { op } => tell(out, op, Err(Error::Journal)),
            Then::Call { call, tell: op } => {
                if let Some(op) = op {
                    tell(out, op, Err(Error::Journal));
                }
                self.wrote_for_call(call);
            }
            Then::Reported { interrupt } => {
                tell(out, interrupt, Ok(Outcome::Ignored));
                self.end_report(Error::Journal, out);
            }
            _ => {}
        }
    }

    pub(super) fn returned(&mut self, out: &mut Vec<Effect>) {
        if self.phase != Phase::Running {
            return;
        }
        self.phase = Phase::Finishing;
        // The finish answers its calls.
        self.landed = None;
        self.inbox_closed = true;
        self.end_waits(Error::Closed, out);
        for mut waiting in drain(&mut self.pending) {
            if !waiting.dropped {
                tell(out, waiting.op, Err(Error::Dropped));
                waiting.dropped = true;
            }
            if matches!(waiting.request, Request::Dispatch { .. }) {
                self.pending.push(waiting);
            }
        }
        for sample in drain(&mut self.samples) {
            tell(out, sample.op, Err(Error::Dropped));
        }
        // A wait may outlive the policy, as no other of these does.
        for op in drain(&mut self.telling) {
            tell(out, op, Err(Error::Closed));
        }
        match self.op {
            Op::Context { op, .. }
            | Op::Call { op, .. }
            | Op::Dispatch { op, .. }
            | Op::Writing { op } => self.drop_op(op, out),
            Op::None | Op::Reporting { .. } => {}
        }
        self.forget_interrupts(out);
        let cause = match self.stop {
            Some(cause) => cause,
            None => Cause::ParentFinished,
        };
        out.push(Effect::CloseChildren(cause));
    }

    /// Queue the last write: a result for each open call that is not to stay open, then the
    /// finish. After a failed write, the finish alone.
    pub(super) fn finish(&mut self) {
        self.phase = Phase::Closing;
        let mut items = if self.failed { Vec::new() } else { self.answers() };
        items.push(agent(Entry::Finished { cause: self.stop }));
        self.enqueue(items, Then::Finished);
    }

    pub(super) fn over(&mut self, journaled: bool, out: &mut Vec<Effect>) {
        self.forget_interrupts(out);
        self.phase = Phase::Over;
        self.inbox_closed = true;
        out.push(Effect::Over { journaled });
    }
}
