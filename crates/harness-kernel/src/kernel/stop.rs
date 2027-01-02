//! Stops and interrupts.

use super::Interrupt;
use super::Mark;
use super::Op;
use super::Phase;
use super::Sample;
use super::State;
use super::check_note;
use super::invalid;
use super::tell;
use crate::ids::DeliveryId;
use crate::ids::Ticket;
use crate::io::Effect;
use crate::io::Error;
use crate::io::Outcome;
use crate::rules::Cause;
use crate::rules::Message;

impl State {
    pub(super) fn stopped(&mut self, cause: Cause, out: &mut Vec<Effect>) {
        if self.stop.is_some() || matches!(self.phase, Phase::Closing | Phase::Over) {
            return;
        }
        self.stop = Some(cause);
        out.push(Effect::Stopped(cause));
        self.abort(cause, out);
        self.forget_interrupts(out);
        self.end_waits(Error::Stopped(cause), out);
        if let Some(resume) = self.resume.take() {
            // Nothing of it is journaled, so the agent can be resumed again.
            out.push(Effect::StopRecovery);
            tell(out, resume.op, Err(Error::Stopped(cause)));
            self.over(false, out);
        }
    }

    /// Tell everything the session runs to stop, unless it was told.
    pub(super) fn abort(&mut self, cause: Cause, out: &mut Vec<Effect>) {
        match self.op {
            Op::Context { op, cut: false } => {
                self.op = Op::Context { op, cut: true };
                out.push(Effect::Abort { op, cause });
            }
            Op::Call { op, cut: false } => {
                self.op = Op::Call { op, cut: true };
                out.push(Effect::Abort { op, cause });
            }
            _ => {}
        }
        let mut by = None;
        if let Some(interrupt) = &self.interrupt {
            by = Some(interrupt.op);
        }
        let mut samples = Vec::new();
        for sample in self.samples.iter() {
            if !sample.cut && !sample.ended {
                out.push(Effect::Abort { op: sample.op, cause });
                samples.push(Sample { op: sample.op, cut: true, by, ended: false });
            } else {
                samples.push(*sample);
            }
        }
        self.samples = samples;
        self.abort_calls(cause, out);
    }

    pub(super) fn abort_calls(&mut self, cause: Cause, out: &mut Vec<Effect>) {
        let Op::Dispatch { op: dispatch, .. } = self.op else { return };
        let mut calls = Vec::new();
        for call in self.calls.iter() {
            let mut call = *call;
            if !call.cut && !call.ended {
                call.cut = true;
                out.push(Effect::AbortCall { dispatch, call: call.id, cause });
            }
            calls.push(call);
        }
        self.calls = calls;
    }

    /// An interrupt now may still be reported.
    pub fn can_be_interrupted(&self) -> bool {
        self.stop.is_none()
            && !self.failed
            && matches!(self.phase, Phase::New | Phase::Starting | Phase::Running)
    }

    /// Interrupt the current work, unless an interrupt of it is pending.
    pub(super) fn interrupt_work(&mut self, interrupt: Interrupt, out: &mut Vec<Effect>) {
        if self.interrupt.is_some() {
            tell(out, interrupt.op, Ok(Outcome::Ignored));
        } else {
            self.interrupt = Some(interrupt);
            self.abort(Cause::Cancelled, out);
        }
    }

    pub(super) fn interrupt_delivery(
        &mut self,
        op: Ticket,
        delivery: DeliveryId,
        note: Option<Message>,
        out: &mut Vec<Effect>,
    ) {
        if let Err(rule) = check_note(&note) {
            tell(out, op, invalid(rule));
        } else if delivery == 0 || delivery > self.queued {
            tell(out, op, Err(Error::UnknownDelivery));
        } else if !self.can_be_interrupted() || delivery <= self.served || self.is_marked(delivery)
        {
            tell(out, op, Ok(Outcome::Ignored));
        } else if delivery <= self.taken {
            self.interrupt_work(Interrupt { op, note }, out);
        } else {
            self.marks.push(Mark { delivery, interrupt: Interrupt { op, note } });
        }
    }

    /// The interrupt an [`Input::Interrupt`](crate::Input::Interrupt) now finds of the same work,
    /// or with `delivery` an
    /// [`Input::InterruptDelivery`](crate::Input::InterruptDelivery) of it: one that waits for its
    /// report, or whose report is queued and of which nobody has been told.
    pub fn interrupt_of(&self, delivery: Option<DeliveryId>) -> Option<Ticket> {
        if let Some(delivery) = delivery {
            if delivery <= self.served {
                return None;
            }
            if delivery > self.taken {
                return self.mark_of(delivery);
            }
        }
        if let Some(interrupt) = &self.interrupt {
            return Some(interrupt.op);
        }
        let mut latest = None;
        for interrupt in self.untold.iter() {
            latest = Some(*interrupt);
        }
        latest
    }

    /// The interrupt whose report is queued or in flight.
    pub fn reporting(&self) -> Option<Ticket> {
        match self.op {
            Op::Reporting { interrupt } => Some(interrupt),
            _ => None,
        }
    }

    fn mark_of(&self, delivery: DeliveryId) -> Option<Ticket> {
        for mark in self.marks.iter() {
            if mark.delivery == delivery {
                return Some(mark.interrupt.op);
            }
        }
        None
    }

    pub(super) fn is_marked(&self, delivery: DeliveryId) -> bool {
        for mark in self.marks.iter() {
            if mark.delivery == delivery {
                return true;
            }
        }
        false
    }

    /// Forget the interrupts nobody is left to be told of. The next then belongs to the work that
    /// follows.
    pub(super) fn forget_untold(&mut self) {
        let mut untold = Vec::new();
        for interrupt in self.untold.iter() {
            if self.is_to_be_told(*interrupt) {
                untold.push(*interrupt);
            }
        }
        self.untold = untold;
    }

    /// An operation waits for the report of `interrupt`, or a sample it cut has yet to end.
    fn is_to_be_told(&self, interrupt: Ticket) -> bool {
        if self.is_reporting(interrupt) && !self.telling.is_empty() {
            return true;
        }
        for sample in self.samples.iter() {
            if !sample.ended && matches!(sample.by, Some(by) if by == interrupt) {
                return true;
            }
        }
        false
    }

    pub(super) fn is_reporting(&self, interrupt: Ticket) -> bool {
        matches!(self.op, Op::Reporting { interrupt: reporting } if reporting == interrupt)
    }

    /// No operation will report the interrupts that wait, and no more are taken.
    pub(super) fn forget_interrupts(&mut self, out: &mut Vec<Effect>) {
        self.untold = Vec::new();
        self.forget_interrupt(out);
        for mark in self.marks.iter() {
            tell(out, mark.interrupt.op, Ok(Outcome::Ignored));
        }
        self.marks = Vec::new();
    }

    pub(super) fn forget_interrupt(&mut self, out: &mut Vec<Effect>) {
        if let Some(interrupt) = self.interrupt.take() {
            tell(out, interrupt.op, Ok(Outcome::Ignored));
        }
    }
}
