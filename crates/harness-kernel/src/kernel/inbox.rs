//! Deliveries and waits for input.

use super::Op;
use super::Phase;
use super::State;
use super::Wait;
use super::drain;
use super::tell;
use crate::ids::Ticket;
use crate::io::Effect;
use crate::io::Error;
use crate::io::Outcome;
use crate::io::Receive;

impl State {
    pub(super) fn deliver(&mut self, out: &mut Vec<Effect>) {
        if self.inbox_closed || self.queued == u64::MAX {
            out.push(Effect::Refused(Error::Closed));
            return;
        }
        self.queued += 1;
        out.push(Effect::Queued(self.queued));
        for wait in drain(&mut self.waits) {
            self.rouse(wait.op, wait.how, out);
        }
    }

    pub(super) fn close_inbox(&mut self, out: &mut Vec<Effect>) {
        // Once it is closed, waits are there for the report of an interrupt.
        if !self.inbox_closed {
            self.inbox_closed = true;
            // They wait, so nothing is queued.
            self.end_waits(Error::Closed, out);
        }
    }

    pub(super) fn end_waits(&mut self, error: Error, out: &mut Vec<Effect>) {
        for wait in self.waits.iter() {
            tell(out, wait.op, Err(error));
        }
        if self.waits_for_input() {
            self.wake();
        }
        self.waits = Vec::new();
    }

    pub(super) fn receive(&mut self, op: Ticket, how: Receive, out: &mut Vec<Effect>) {
        if let Some(error) = self.refuses(how) {
            tell(out, op, Err(error));
        } else if !(how == Receive::Ready && self.end_work(op, out)) {
            self.receive_queued(op, how, out);
        }
    }

    /// Why the agent may not receive, if it may not.
    fn refuses(&self, how: Receive) -> Option<Error> {
        if self.phase != Phase::Running {
            Some(Error::Closed)
        } else if how == Receive::Take {
            None
        } else if self.failed {
            Some(Error::Journal)
        } else {
            self.stop.map(Error::Stopped)
        }
    }

    /// End the current work, as the policy is about to wait for input, unless an operation is at
    /// it. True if `op` learns of an interrupt instead, once nothing else changes the history:
    /// whoever closed the inbox may interrupt the work that is left, and the policy is to hear of
    /// it before it reads `Closed` as a clean end. That holds until the report is queued. A policy
    /// that dropped the operation the report was for has given up hearing of it, and reads
    /// `Closed`.
    fn end_work(&mut self, op: Ticket, out: &mut Vec<Effect>) -> bool {
        if self.is_engaged() {
            return false;
        }
        if self.keeps_interrupt() {
            self.waits.push(Wait { op, how: Receive::Ready });
            return true;
        }
        self.rest(out);
        false
    }

    /// An interrupt is pending that a wait for input reports.
    pub(super) fn keeps_interrupt(&self) -> bool {
        self.inbox_closed && self.interrupt.is_some()
    }

    /// Report the interrupt to the waits that are there for it, once nothing is in progress.
    pub(super) fn report_to_waits(&mut self) {
        if !(self.keeps_interrupt() && matches!(self.op, Op::None)) {
            return;
        }
        for wait in drain(&mut self.waits) {
            if self.interrupt.is_some() {
                self.report(wait.op, false);
            } else {
                self.telling.push(wait.op);
            }
        }
    }

    fn receive_queued(&mut self, op: Ticket, how: Receive, out: &mut Vec<Effect>) {
        if self.taken < self.queued {
            if how == Receive::Take {
                self.take_delivery(op, out);
            } else {
                // The rest is this wait's now, not that of those told before.
                if how == Receive::Ready {
                    self.roused = Vec::new();
                }
                self.rouse(op, how, out);
            }
        } else if self.inbox_closed {
            if how == Receive::Ready {
                self.wake();
            }
            tell(out, op, Err(Error::Closed));
        } else if how == Receive::Take {
            tell(out, op, Ok(Outcome::Empty));
        } else {
            self.waits.push(Wait { op, how });
        }
    }

    /// Tell a wait that a delivery is queued.
    fn rouse(&mut self, op: Ticket, how: Receive, out: &mut Vec<Effect>) {
        if self.resting && how == Receive::Ready {
            self.roused.push(op);
        }
        tell(out, op, Ok(Outcome::Ready));
    }

    /// Take the next delivery, which work then serves: the current work, or new work after a rest.
    pub(super) fn take_delivery(&mut self, op: Ticket, out: &mut Vec<Effect>) {
        self.taken += 1;
        self.wake();
        tell(out, op, Ok(Outcome::Took(self.taken)));
        for mark in drain(&mut self.marks) {
            if mark.delivery == self.taken {
                self.interrupt_work(mark.interrupt, out);
            } else {
                self.marks.push(mark);
            }
        }
    }

    /// The policy is in an operation it has not dropped, or between the two of a step.
    pub(super) fn is_engaged(&self) -> bool {
        let working = match self.op {
            Op::None => self.stepping && self.landed.is_some(),
            Op::Reporting { .. } => !self.telling.is_empty(),
            _ => !self.dropped,
        };
        working || !self.samples.is_empty() || self.is_asked()
    }

    /// An operation the policy has not dropped waits to begin.
    fn is_asked(&self) -> bool {
        for waiting in self.pending.iter() {
            if !waiting.dropped {
                return true;
            }
        }
        false
    }

    pub(super) fn waits_for_input(&self) -> bool {
        for wait in self.waits.iter() {
            if wait.how == Receive::Ready {
                return true;
            }
        }
        false
    }

    /// The current work is over, and an interrupt no operation reported with it.
    pub(super) fn rest(&mut self, out: &mut Vec<Effect>) {
        self.resting = true;
        self.served = self.taken;
        self.forget_interrupt(out);
    }

    /// The policy goes on, with or without a delivery.
    pub(super) fn wake(&mut self) {
        self.resting = false;
        self.roused = Vec::new();
    }

    /// The future of a wait was dropped. The last one takes the rest with it.
    pub(super) fn wake_if_none_waits(&mut self) {
        if self.roused.is_empty() && !self.waits_for_input() {
            self.wake();
        }
    }
}
