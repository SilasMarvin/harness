//! Tool calls, and the dispatch that runs them.

use super::Call;
use super::Op;
use super::Phase;
use super::State;
use super::Then;
use super::agent;
use super::one;
use super::results;
use super::tell;
use crate::ids::CallId;
use crate::ids::Ticket;
use crate::ids::has;
use crate::io::CallEnd;
use crate::io::Effect;
use crate::io::Error;
use crate::io::Item;
use crate::io::Outcome;
use crate::io::Reply;
use crate::io::Source;
use crate::rules::Cause;
use crate::rules::Entry;

impl State {
    /// Drive the dispatch in progress: start calls, or end it.
    pub(super) fn dispatch(&mut self, out: &mut Vec<Effect>) {
        let Op::Dispatch { op, max } = self.op else { return };
        let halted = self.failed || self.dropped || self.stop.is_some() || self.interrupt.is_some();
        if !halted {
            self.start_calls(op, max, out);
        }
        if !self.calls.is_empty() {
            return;
        }
        if self.failed {
            self.end(op, Err(Error::Journal), out);
        } else if let Some(cause) = self.stop {
            self.answer_open(op, Err(Error::Stopped(cause)), out);
        } else if self.dropped {
            self.answer_open(op, Err(Error::Dropped), out);
        } else if self.interrupt.is_some() {
            self.report(op, false);
        } else {
            self.end(op, Ok(Outcome::Completed), out);
        }
    }

    pub(super) fn start_calls(&mut self, dispatch: Ticket, max: usize, out: &mut Vec<Effect>) {
        let mut running = 0;
        for call in self.calls.iter() {
            if !call.ended {
                running += 1;
            }
        }
        // Calls start in the order they are open in. Until the dispatch is halted, one leaves
        // `calls` only as its result closes it, so those started are the first of the open ones.
        let mut at = self.calls.len();
        while at < self.history.open().len() && (running < max || running == 0) {
            let id = self.history.open()[at];
            let parked = has(self.history.parked(), id);
            let call = Call { id, cut: false, ended: false, parked, waiting: false, writes: 0 };
            self.calls.push(call);
            out.push(Effect::StartCall { dispatch, call: id });
            running += 1;
            at += 1;
        }
    }

    /// End the operation in progress once every open call that is not to stay open is answered.
    pub(super) fn answer_open(&mut self, op: Ticket, reply: Reply, out: &mut Vec<Effect>) {
        let items = self.answers();
        if items.is_empty() {
            self.end(op, reply, out);
        } else {
            self.write_last(op, items, reply, false);
        }
    }

    /// An error result for each open call, but for a parked one that is to outlive this run: one
    /// that a shutdown or the return of the policy leaves. While the policy goes on, an open call
    /// would be in the way of its next operation.
    pub(super) fn answers(&self) -> Vec<Item> {
        let (keep, source) = match self.stop {
            Some(Cause::Cancelled | Cause::ParentFinished) => (false, Source::Cancelled),
            Some(Cause::ShutDown) => (self.keep_parked, Source::Unknown),
            None => (self.keep_parked && self.phase != Phase::Running, Source::Cancelled),
        };
        let mut items = Vec::new();
        for call in self.history.open().iter() {
            if !(keep && has(self.history.parked(), *call)) {
                items.push(Item { entry: results(one(*call)), source });
            }
        }
        items
    }

    /// Where the call is in `calls`, if `dispatch` started it and it has not ended.
    pub(super) fn running_call(&self, dispatch: Ticket, id: CallId) -> Option<usize> {
        if !matches!(self.op, Op::Dispatch { op, .. } if op == dispatch) {
            return None;
        }
        let mut at = 0;
        while at < self.calls.len() {
            if self.calls[at].id == id && !self.calls[at].ended {
                return Some(at);
            }
            at += 1;
        }
        None
    }

    pub(super) fn call_ended(&mut self, dispatch: Ticket, id: CallId, end: CallEnd) {
        let Some(at) = self.running_call(dispatch, id) else { return };
        let call = self.calls[at];
        // What a call returned while a shutdown stopped its park is no decision about the call.
        let kept = call.cut && call.parked && matches!(self.stop, Some(Cause::ShutDown));
        let source = match end {
            CallEnd::Returned if !kept => Some(Source::Returned { dispatch, call: id }),
            CallEnd::Stopped if !call.cut => Some(Source::Cancelled),
            _ => None,
        };
        self.calls[at].ended = true;
        if let Some(source) = source
            && !self.failed
        {
            self.write_for_call(at, Item { entry: results(one(id)), source }, None);
        }
        self.forget_calls();
    }

    pub(super) fn park(&mut self, op: Ticket, dispatch: Ticket, id: CallId, out: &mut Vec<Effect>) {
        if !self.keep_parked {
            tell(out, op, Err(Error::NotKept));
            return;
        }
        let Some(at) = self.running_call(dispatch, id) else {
            tell(out, op, Err(Error::CallOver));
            return;
        };
        let call = self.calls[at];
        if call.cut {
            tell(out, op, Err(Error::CallOver));
        } else if call.waiting {
            tell(out, op, Err(Error::AlreadyParked));
        } else {
            self.calls[at].waiting = true;
            if call.parked {
                // It was parked when an earlier run ended.
                tell(out, op, Ok(Outcome::Completed));
            } else {
                self.calls[at].parked = true;
                self.write_for_call(at, agent(Entry::Parked(id)), Some(op));
            }
        }
    }

    pub(super) fn unpark(
        &mut self,
        op: Ticket,
        dispatch: Ticket,
        id: CallId,
        out: &mut Vec<Effect>,
    ) {
        if let Some(at) = self.running_call(dispatch, id)
            && !self.calls[at].cut
            && self.calls[at].waiting
        {
            self.calls[at].waiting = false;
            self.calls[at].parked = false;
            self.write_for_call(at, agent(Entry::Unparked(id)), Some(op));
        } else {
            tell(out, op, Err(Error::CallOver));
        }
    }

    pub(super) fn write_for_call(&mut self, at: usize, item: Item, tell: Option<Ticket>) {
        self.calls[at].writes += 1;
        let call = self.calls[at].id;
        self.enqueue(one(item), Then::Call { call, tell });
    }

    /// A write for the call was acknowledged or lost.
    pub(super) fn wrote_for_call(&mut self, id: CallId) {
        let mut calls = Vec::new();
        for call in self.calls.iter() {
            let mut call = *call;
            if call.id == id && call.writes > 0 {
                call.writes -= 1;
            }
            calls.push(call);
        }
        self.calls = calls;
        self.forget_calls();
    }

    /// Forget the calls that have ended and whose writes are done.
    pub(super) fn forget_calls(&mut self) {
        let mut calls = Vec::new();
        for call in self.calls.iter() {
            if !call.ended || call.writes > 0 {
                calls.push(*call);
            }
        }
        self.calls = calls;
    }
}
