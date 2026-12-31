//! The session's operations.

use super::Op;
use super::Sample;
use super::State;
use super::Then;
use super::check_all;
use super::drain;
use super::give;
use super::invalid;
use super::one;
use super::results;
use super::tell;
use crate::ids::Ticket;
use crate::ids::has;
use crate::ids::without;
use crate::io::ContextEnd;
use crate::io::Effect;
use crate::io::Error;
use crate::io::Item;
use crate::io::Outcome;
use crate::io::Reply;
use crate::io::Request;
use crate::io::Source;
use crate::rules::Cause;
use crate::rules::Checkpoint;
use crate::rules::Entry;
use crate::rules::History;
use crate::rules::Message;
use crate::rules::Role;
use crate::rules::Rule;

impl State {
    pub(super) fn begin(&mut self, op: Ticket, request: Request, out: &mut Vec<Effect>) {
        self.landed = None;
        self.stepping = matches!(request, Request::Step);
        if self.failed {
            tell(out, op, Err(Error::Journal));
            return;
        }
        match request {
            Request::Push(messages) => self.push(op, messages, out),
            Request::Checkpoint(messages) => self.checkpoint(op, messages, out),
            Request::Dispatch { max } => {
                if self.history.open().is_empty() {
                    tell(out, op, Ok(Outcome::Completed));
                } else {
                    self.op = Op::Dispatch { op, max };
                    self.dispatch(out);
                }
            }
            Request::Context | Request::Call | Request::Step | Request::Sample => {
                if let Some(cause) = self.stop {
                    tell(out, op, Err(Error::Stopped(cause)));
                } else if self.interrupt.is_some() {
                    self.report(op, false);
                } else {
                    self.start_chain(op, request, out);
                }
            }
        }
    }

    pub(super) fn push(&mut self, op: Ticket, messages: Vec<Message>, out: &mut Vec<Effect>) {
        if let Err(broken) = check_all(&self.history, &messages) {
            tell(out, op, Err(Error::Invalid(broken)));
        } else if messages.is_empty() {
            tell(out, op, Ok(Outcome::Completed));
        } else {
            let mut items = Vec::new();
            give(&mut items, op, messages);
            self.write_last(op, items, Ok(Outcome::Completed), false);
        }
    }

    pub(super) fn checkpoint(&mut self, op: Ticket, messages: Vec<Message>, out: &mut Vec<Effect>) {
        let entry = Entry::Checkpoint(Checkpoint {
            messages,
            turns: self.history.turns(),
            reply: self.history.ends_in_reply(),
            interrupted: self.history.is_interrupted(),
        });
        if let Err(rule) = self.history.check(&entry) {
            self.end(op, invalid(rule), out);
        } else {
            let items = one(Item { entry, source: Source::Given(op) });
            self.write_last(op, items, Ok(Outcome::Completed), false);
        }
    }

    /// Start the middleware chain of a context update, a call or a sample.
    pub(super) fn start_chain(&mut self, op: Ticket, request: Request, out: &mut Vec<Effect>) {
        if matches!(request, Request::Sample) {
            self.samples.push(Sample { op, cut: false, by: None, ended: false });
        } else if !self.history.open().is_empty() {
            tell(out, op, invalid(Rule::Unanswered));
            return;
        } else if matches!(request, Request::Context) {
            self.op = Op::Context { op, cut: false };
        } else if self.history.turns() == u32::MAX {
            tell(out, op, invalid(Rule::TurnOverflow));
            return;
        } else {
            self.op = Op::Call { op, cut: false };
        }
        out.push(Effect::Run(op));
    }

    pub(super) fn context_ended(&mut self, op: Ticket, end: ContextEnd, out: &mut Vec<Effect>) {
        if !matches!(self.op, Op::Context { op: running, .. } if running == op) {
            return;
        }
        if self.failed {
            self.end(op, Err(Error::Journal), out);
        } else if let Some(cause) = self.stop {
            self.end(op, Err(Error::Stopped(cause)), out);
        } else if self.interrupt.is_some() {
            self.report(op, false);
        } else {
            match end {
                ContextEnd::Same => self.end(op, Ok(Outcome::Completed), out),
                ContextEnd::Replace(messages) => self.checkpoint(op, messages, out),
                ContextEnd::Failed => self.end(op, Err(Error::Failed), out),
            }
        }
    }

    pub(super) fn model_ended(
        &mut self,
        op: Ticket,
        reply: Option<Message>,
        text: bool,
        out: &mut Vec<Effect>,
    ) {
        if !matches!(self.op, Op::Call { op: running, .. } if running == op) {
            self.sample_ended(op, reply, out);
            return;
        }
        if self.failed {
            self.end(op, Err(Error::Journal), out);
        } else if let Some(cause) = self.stop {
            self.end(op, Err(Error::Stopped(cause)), out);
        } else if self.interrupt.is_some() {
            self.report(op, text);
        } else if let Some(message) = reply {
            let entry = Entry::Message { message, reply: true };
            if let Err(rule) = self.history.check(&entry) {
                self.end(op, invalid(rule), out);
            } else {
                let items = one(Item { entry, source: Source::Given(op) });
                self.write_last(op, items, Ok(Outcome::Completed), true);
            }
        } else {
            self.end(op, Err(Error::Failed), out);
        }
    }

    pub(super) fn sample_ended(
        &mut self,
        op: Ticket,
        reply: Option<Message>,
        out: &mut Vec<Effect>,
    ) {
        if !self.is_sampling(op) {
            return;
        }
        let Some(sample) = self.remove_sample(op) else { return };
        if self.failed {
            tell(out, op, Err(Error::Journal));
        } else if let Some(cause) = self.stop {
            tell(out, op, Err(Error::Stopped(cause)));
        } else if let Some(interrupt) = sample.by {
            self.sample_interrupted(op, interrupt, out);
        } else if let Some(message) = reply {
            let entry = Entry::Message { message, reply: true };
            if let Err(rule) = History::new().check(&entry) {
                tell(out, op, invalid(rule));
            } else {
                let items = one(Item { entry: Entry::Record, source: Source::Given(op) });
                self.samples.push(Sample { op, cut: false, by: None, ended: true });
                self.enqueue(items, Then::Sampled { op });
            }
        } else {
            tell(out, op, Err(Error::Failed));
        }
    }

    /// Sample `op`, which `interrupt` cut, has ended. It learns of that interrupt alone, once its
    /// report is durable, and no other interrupt may have cut it: a later one may be pending.
    fn sample_interrupted(&mut self, op: Ticket, interrupt: Ticket, out: &mut Vec<Effect>) {
        if matches!(&self.interrupt, Some(pending) if pending.op == interrupt) {
            self.report(op, false);
        } else if self.is_reporting(interrupt) {
            self.telling.push(op);
        } else {
            self.untold = without(&self.untold, interrupt);
            tell(out, op, Err(Error::Interrupted));
        }
    }

    /// The chain of sample `op` is running.
    pub(super) fn is_sampling(&self, op: Ticket) -> bool {
        for sample in self.samples.iter() {
            if sample.op == op {
                return !sample.ended;
            }
        }
        false
    }

    pub(super) fn remove_sample(&mut self, op: Ticket) -> Option<Sample> {
        let mut found = None;
        let mut kept = Vec::new();
        for sample in self.samples.iter() {
            if sample.op == op {
                found = Some(*sample);
            } else {
                kept.push(*sample);
            }
        }
        self.samples = kept;
        found
    }

    /// Queue the write that ends the operation in progress.
    pub(super) fn write_last(&mut self, op: Ticket, items: Vec<Item>, reply: Reply, landed: bool) {
        self.op = Op::Writing { op };
        self.enqueue(items, Then::Done { op, reply, landed });
    }

    /// End the operation in progress.
    pub(super) fn end(&mut self, op: Ticket, reply: Reply, out: &mut Vec<Effect>) {
        self.op = Op::None;
        if self.dropped {
            self.dropped = false;
        } else {
            tell(out, op, reply);
        }
    }

    /// Journal the interrupt of the current work: what the interrupt left, a `cancelled` result
    /// for each open call, its note, then the interrupt. The work it found ends here. `op` learns
    /// of it once it is durable. `text`: `op` is a call whose streamed text is a reply cut off.
    pub(super) fn report(&mut self, op: Ticket, text: bool) {
        let Some(interrupt) = self.interrupt.take() else { return };
        let mut items = Vec::new();
        if text {
            let message = Message { role: Role::Assistant, uses: Vec::new(), results: Vec::new() };
            let entry = Entry::Message { message, reply: true };
            items.push(Item { entry, source: Source::Cut(op) });
        }
        for call in self.history.open().iter() {
            items.push(Item { entry: results(one(*call)), source: Source::Cancelled });
        }
        let source = Source::Interrupt(interrupt.op);
        let noted = interrupt.note.is_some();
        if let Some(message) = interrupt.note {
            let entry = Entry::Message { message, reply: false };
            items.push(Item { entry, source });
        }
        items.push(Item { entry: Entry::Interrupted { note: noted }, source });
        self.op = Op::Reporting { interrupt: interrupt.op };
        self.landed = None;
        self.served = self.taken;
        self.untold.push(interrupt.op);
        self.telling.push(op);
        self.enqueue(items, Then::Reported { interrupt: interrupt.op });
    }

    /// The future waiting for `op` is gone.
    pub(super) fn drop_op(&mut self, op: Ticket, out: &mut Vec<Effect>) {
        if self.drop_waiting(op) {
            tell(out, op, Err(Error::Dropped));
            self.wake_if_none_waits();
            return;
        }
        if has(&self.roused, op) {
            self.roused = without(&self.roused, op);
            self.wake_if_none_waits();
            return;
        }
        match self.op {
            Op::Context { op: running, .. } | Op::Call { op: running, .. } if running == op => {
                self.end(op, Err(Error::Dropped), out);
            }
            Op::Dispatch { op: running, .. } if running == op && !self.dropped => {
                tell(out, op, Err(Error::Dropped));
                self.dropped = true;
                self.abort_calls(Cause::Cancelled, out);
            }
            Op::Writing { op: running } if running == op && !self.dropped => {
                tell(out, op, Err(Error::Dropped));
                self.dropped = true;
            }
            Op::None => {
                // Its reply was sent and never seen, so nobody will dispatch the calls.
                if matches!(self.landed, Some(landed) if landed == op) {
                    self.abandon(op);
                }
            }
            _ => {}
        }
    }

    /// Answer the open calls, as nobody will dispatch them.
    pub(super) fn abandon(&mut self, op: Ticket) {
        self.landed = None;
        self.op = Op::Dispatch { op, max: 0 };
        self.dropped = true;
    }

    /// Forget `op` where nothing but its reply depends on it. Whether it was found.
    pub(super) fn drop_waiting(&mut self, op: Ticket) -> bool {
        if self.remove_sample(op).is_some() {
            return true;
        }
        if has(&self.telling, op) {
            self.telling = without(&self.telling, op);
            return true;
        }
        let mut found = false;
        let mut waits = Vec::new();
        for wait in self.waits.iter() {
            if wait.op == op {
                found = true;
            } else {
                waits.push(*wait);
            }
        }
        self.waits = waits;
        let mut pending = Vec::new();
        for mut waiting in drain(&mut self.pending) {
            if waiting.op == op && !waiting.dropped {
                found = true;
                waiting.dropped = true;
            }
            if !waiting.dropped || matches!(waiting.request, Request::Dispatch { .. }) {
                pending.push(waiting);
            }
        }
        self.pending = pending;
        found
    }
}
