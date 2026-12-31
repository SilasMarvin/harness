//! The state machine.

mod calls;
mod inbox;
#[cfg(test)]
mod invariant;
mod ops;
mod start;
mod stop;
mod write;

use core::mem::replace;

use crate::ids::CallId;
use crate::ids::DeliveryId;
use crate::ids::Ticket;
use crate::io::Effect;
use crate::io::Error;
use crate::io::Input;
use crate::io::Item;
use crate::io::Outcome;
use crate::io::Receive;
use crate::io::Reply;
use crate::io::Request;
use crate::io::Source;
use crate::io::Written;
use crate::rules::Cause;
use crate::rules::Entry;
use crate::rules::History;
use crate::rules::Invalid;
use crate::rules::Message;
use crate::rules::Role;
use crate::rules::Rule;

/// Where the agent is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Not started. Its inbox already takes deliveries.
    New,
    /// Its start is not complete.
    Starting,
    /// Its policy runs.
    Running,
    /// Its policy has returned, and its calls and sub-agents are ending.
    Finishing,
    /// Its `Finished` entry is queued or being written. Nothing more is accepted.
    Closing,
    /// Nothing more happens.
    Over,
}

/// One agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    keep_parked: bool,
    phase: Phase,
    /// The history the acknowledged writes give.
    history: History,
    stop: Option<Cause>,
    /// A write failed.
    failed: bool,
    /// The newest ticket.
    ticket: Ticket,
    resume: Option<Resume>,

    /// The write the journal has not acknowledged.
    writing: Option<Writing>,
    /// Writes waiting for it, oldest first.
    queue: Vec<Write>,

    op: Op,
    /// The future waiting for `op` was dropped.
    dropped: bool,
    /// The latest operation, if it is a call that replied with calls open.
    landed: Option<Ticket>,
    /// The operation begun last is a [`Request::Step`].
    stepping: bool,
    /// Operations waiting for `op`, oldest first.
    pending: Vec<Pending>,
    samples: Vec<Sample>,
    /// The calls of the [`Op::Dispatch`] in progress that are running or being answered.
    calls: Vec<Call>,

    /// Deliveries accepted, and of them those taken.
    queued: DeliveryId,
    taken: DeliveryId,
    inbox_closed: bool,
    waits: Vec<Wait>,

    /// The policy waits for input, or was told of a delivery and has yet to take it.
    resting: bool,
    /// The waits told last, but for those dropped since.
    roused: Vec<Ticket>,
    /// The deliveries up to this one were taken by work that has ended.
    served: DeliveryId,
    /// The interrupt of the current work, until its report is queued.
    interrupt: Option<Interrupt>,
    /// The interrupts whose report was queued and of which nobody has been told, while someone who
    /// is to be told is left.
    untold: Vec<Ticket>,
    /// Interrupts of deliveries not yet taken.
    marks: Vec<Mark>,
    /// Who waits for the [`Op::Reporting`] in progress.
    telling: Vec<Ticket>,

    /// The policy has returned and its sub-agents have finished.
    children_closed: bool,
}

/// The operation in progress. Samples are apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
    None,
    Context {
        op: Ticket,
        cut: bool,
    },
    Call {
        op: Ticket,
        cut: bool,
    },
    Dispatch {
        op: Ticket,
        max: usize,
    },
    /// Its last write is queued or in flight.
    Writing {
        op: Ticket,
    },
    /// The report of this interrupt is queued or in flight.
    Reporting {
        interrupt: Ticket,
    },
}

/// A resume whose tools are recovering results. Nothing of it is journaled.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Resume {
    op: Ticket,
    seed: Vec<Message>,
    /// The calls to answer.
    answer: Vec<CallId>,
    /// Those of them whose tool is still recovering.
    recovering: Vec<CallId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Pending {
    op: Ticket,
    request: Request,
    /// The future waiting for it was dropped. Only a dispatch then stays, to answer the calls.
    dropped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Sample {
    op: Ticket,
    /// It was told to stop, as it is once.
    cut: bool,
    /// The interrupt it was told to stop for.
    by: Option<Ticket>,
    /// Its chain has ended, and its record is queued or in flight.
    ended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Call {
    id: CallId,
    cut: bool,
    ended: bool,
    /// It is parked, once its queued writes are durable.
    parked: bool,
    /// It waits in a park.
    waiting: bool,
    /// Its writes not yet acknowledged.
    writes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Wait {
    op: Ticket,
    how: Receive,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Interrupt {
    op: Ticket,
    note: Option<Message>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Mark {
    delivery: DeliveryId,
    interrupt: Interrupt,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Write {
    items: Vec<Item>,
    then: Then,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Writing {
    /// The history once it is durable.
    after: History,
    then: Then,
}

/// What a write was for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Then {
    /// A new agent's spawn.
    Spawned {
        op: Ticket,
    },
    /// A resumed agent's spawn, and all else the resume appends.
    Resumed {
        op: Ticket,
    },
    /// The end of [`Op::Writing`]. `landed`: it appended a model reply.
    Done {
        op: Ticket,
        reply: Reply,
        landed: bool,
    },
    /// The end of a sample.
    Sampled {
        op: Ticket,
    },
    /// A tool's record.
    Recorded {
        op: Ticket,
    },
    /// A result, or a change of a park, of a call.
    Call {
        call: CallId,
        tell: Option<Ticket>,
    },
    /// The end of [`Op::Reporting`].
    Reported {
        interrupt: Ticket,
    },
    Finished,
}

/// Take `input`, and return what the driver must do, in order.
pub fn step(state: &mut State, input: Input) -> Vec<Effect> {
    let mut out = Vec::new();
    if state.admit(&input) {
        state.take(input, &mut out);
        state.settle(&mut out);
    } else {
        out.push(Effect::Refused(Error::UsedTicket));
    }
    out
}

impl State {
    /// An agent not yet started. `keep_parked`: its calls may park, and a parked call outlives a
    /// shutdown unanswered.
    pub fn new(keep_parked: bool) -> Self {
        Self {
            keep_parked,
            phase: Phase::New,
            history: History::new(),
            stop: None,
            failed: false,
            ticket: 0,
            resume: None,
            writing: None,
            queue: Vec::new(),
            op: Op::None,
            dropped: false,
            landed: None,
            stepping: false,
            pending: Vec::new(),
            samples: Vec::new(),
            calls: Vec::new(),
            queued: 0,
            taken: 0,
            inbox_closed: false,
            waits: Vec::new(),
            resting: false,
            roused: Vec::new(),
            served: 0,
            interrupt: None,
            untold: Vec::new(),
            marks: Vec::new(),
            telling: Vec::new(),
            children_closed: false,
        }
    }

    /// Where the agent is in its life.
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// What the agent's durable history implies.
    pub fn history(&self) -> &History {
        &self.history
    }

    /// What stopped the agent, if anything did.
    pub fn stop(&self) -> Option<Cause> {
        self.stop
    }

    /// The agent's inbox takes no more deliveries.
    pub fn is_inbox_closed(&self) -> bool {
        self.inbox_closed
    }

    /// The policy does nothing but wait for input.
    pub fn is_waiting(&self) -> bool {
        self.resting && self.waits_for_input()
    }

    /// Whether the ticket of `input`, if it has one, is new. Notes it if so.
    fn admit(&mut self, input: &Input) -> bool {
        let op = match input {
            Input::Spawn { op, .. }
            | Input::Resume { op, .. }
            | Input::Begin { op, .. }
            | Input::Record { op }
            | Input::Park { op, .. }
            | Input::Unpark { op, .. }
            | Input::Receive { op, .. }
            | Input::Interrupt { op, .. }
            | Input::InterruptDelivery { op, .. } => *op,
            _ => return true,
        };
        if op <= self.ticket {
            return false;
        }
        self.ticket = op;
        true
    }

    fn take(&mut self, input: Input, out: &mut Vec<Effect>) {
        match input {
            Input::Spawn { op, seed } => self.spawn(op, seed, out),
            Input::Resume { op, journal, seed } => self.start_resume(op, &journal, seed, out),
            Input::Recovered(call) => self.recovered(call),
            Input::Begin { op, request } => {
                if self.phase == Phase::Running {
                    self.wake();
                    self.pending.push(Pending { op, request, dropped: false });
                } else {
                    tell(out, op, Err(Error::Closed));
                }
            }
            Input::Drop(op) => self.drop_op(op, out),
            Input::ContextEnded { op, end } => self.context_ended(op, end, out),
            Input::ModelEnded { op, reply, text } => self.model_ended(op, reply, text, out),
            Input::CallEnded { dispatch, call, end } => self.call_ended(dispatch, call, end),
            Input::Record { op } => self.record(op, out),
            Input::Park { op, dispatch, call } => self.park(op, dispatch, call, out),
            Input::Unpark { op, dispatch, call } => self.unpark(op, dispatch, call, out),
            Input::Deliver => self.deliver(out),
            Input::CloseInbox => self.close_inbox(out),
            Input::Receive { op, how } => self.receive(op, how, out),
            Input::Interrupt { op, note } => {
                if let Err(rule) = check_note(&note) {
                    tell(out, op, invalid(rule));
                } else if self.resting
                    || self.phase == Phase::New
                    || !self.can_be_interrupted()
                    || !self.untold.is_empty()
                {
                    tell(out, op, Ok(Outcome::Ignored));
                } else {
                    self.interrupt_work(Interrupt { op, note }, out);
                }
            }
            Input::InterruptDelivery { op, delivery, note } => {
                self.interrupt_delivery(op, delivery, note, out)
            }
            Input::Stop(cause) => self.stopped(cause, out),
            Input::Written(Written::Durable) => self.durable(out),
            Input::Written(Written::Failed) => self.write_failed(false, out),
            Input::Written(Written::Refused) => self.write_failed(true, out),
            Input::Returned => self.returned(out),
            Input::ChildrenClosed => {
                if self.phase == Phase::Finishing {
                    self.children_closed = true;
                }
            }
        }
    }
}

fn tell(out: &mut Vec<Effect>, op: Ticket, reply: Reply) {
    out.push(Effect::Reply { op, reply });
}

/// The answer to a request that breaks `rule` as a whole.
fn invalid(rule: Rule) -> Reply {
    Err(Error::Invalid(Invalid { at: 0, rule }))
}

/// All of `items`, leaving it empty.
fn drain<T>(items: &mut Vec<T>) -> Vec<T> {
    replace(items, Vec::new())
}

fn one<T>(item: T) -> Vec<T> {
    let mut items = Vec::new();
    items.push(item);
    items
}

fn agent(entry: Entry) -> Item {
    Item { entry, source: Source::Agent }
}

/// A tool message with a result for each of `calls`.
fn results(calls: Vec<CallId>) -> Entry {
    let message = Message { role: Role::Tool, uses: Vec::new(), results: calls };
    Entry::Message { message, reply: false }
}

/// Append `messages`, which request `op` brought, to `items`.
fn give(items: &mut Vec<Item>, op: Ticket, messages: Vec<Message>) {
    for message in messages {
        let entry = Entry::Message { message, reply: false };
        items.push(Item { entry, source: Source::Given(op) });
    }
}

/// Whether `messages` may follow `history`, one after another.
fn check_all(history: &History, messages: &[Message]) -> Result<(), Invalid> {
    let mut history = history.clone();
    let mut at = 0;
    while at < messages.len() {
        match history.append(&messages[at], false) {
            Ok(next) => history = next,
            Err(rule) => return Err(Invalid { at, rule }),
        }
        at += 1;
    }
    Ok(())
}

fn after_all(history: &History, items: &[Item]) -> Result<History, Rule> {
    let mut history = history.clone();
    for item in items.iter() {
        history.apply(&item.entry)?;
    }
    Ok(history)
}

/// A note is a user message, whose shape the rules allow.
fn check_note(note: &Option<Message>) -> Result<(), Rule> {
    match note {
        None => Ok(()),
        Some(message) => {
            if message.role != Role::User {
                return Err(Rule::NotUser);
            }
            History::new().append(message, false)?;
            Ok(())
        }
    }
}
