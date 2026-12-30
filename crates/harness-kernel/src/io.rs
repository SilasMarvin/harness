//! What the driver tells the kernel, and what the kernel asks of the driver.

use crate::ids::CallId;
use crate::ids::DeliveryId;
use crate::ids::Ticket;
use crate::rules::Cause;
use crate::rules::Entry;
use crate::rules::Invalid;
use crate::rules::Message;

/// Something that happened, or that someone asks of the agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Input {
    /// Start a new agent whose history begins with `seed`. Replies once it is journaled; the
    /// agent then runs.
    Spawn {
        /// Its ticket.
        op: Ticket,
        /// The first messages.
        seed: Vec<Message>,
    },
    /// Continue the agent whose journal reads `journal`, then append `seed`. Replies once the
    /// agent runs. Refused before anything is journaled if the journal or the seed breaks a rule.
    Resume {
        /// Its ticket.
        op: Ticket,
        /// The records read: all of the agent's, or its newest checkpoint and those after it.
        journal: Vec<Entry>,
        /// The messages to append.
        seed: Vec<Message>,
    },
    /// The [`Effect::Recover`] of this call ended, with or without a result.
    Recovered(CallId),
    /// Start one of the session's operations. It waits for an earlier one that was dropped and is
    /// still winding down.
    Begin {
        /// Its ticket.
        op: Ticket,
        /// The operation.
        request: Request,
    },
    /// The future waiting for this operation or wait for input was dropped before it returned,
    /// whether or not its reply had been sent. Ignored for any other ticket.
    Drop(Ticket),
    /// The context middleware of a [`Request::Context`] ended.
    ContextEnded {
        /// The operation.
        op: Ticket,
        /// How.
        end: ContextEnd,
    },
    /// The model chain of a [`Request::Call`], [`Request::Step`] or [`Request::Sample`] ended.
    ModelEnded {
        /// The operation.
        op: Ticket,
        /// The reply, or `None` if the chain failed or was aborted.
        reply: Option<Message>,
        /// Text worth keeping was streamed, should an interrupt have cut the call off.
        text: bool,
    },
    /// A tool call and everything it started ended.
    CallEnded {
        /// The dispatch that started it.
        dispatch: Ticket,
        /// The call.
        call: CallId,
        /// How.
        end: CallEnd,
    },
    /// Journal a custom event, in the order asked.
    Record {
        /// Its ticket.
        op: Ticket,
    },
    /// The call is about to wait for something outside the agent. The wait may begin once this
    /// replies [`Outcome::Completed`].
    Park {
        /// Its ticket.
        op: Ticket,
        /// The dispatch that started the call.
        dispatch: Ticket,
        /// The call.
        call: CallId,
    },
    /// The wait ended or was dropped. What it guards may run once this replies
    /// [`Outcome::Completed`].
    Unpark {
        /// Its ticket.
        op: Ticket,
        /// The dispatch that started the call.
        dispatch: Ticket,
        /// The call.
        call: CallId,
    },
    /// Put a delivery in the agent's inbox.
    Deliver,
    /// Accept no more deliveries.
    CloseInbox,
    /// Take or await a delivery.
    Receive {
        /// Its ticket.
        op: Ticket,
        /// Which.
        how: Receive,
    },
    /// Interrupt the current work.
    Interrupt {
        /// Its ticket.
        op: Ticket,
        /// A user message to append when the interrupt is reported.
        note: Option<Message>,
    },
    /// Interrupt the work that serves a delivery.
    InterruptDelivery {
        /// Its ticket.
        op: Ticket,
        /// The delivery.
        delivery: DeliveryId,
        /// A user message to append when the interrupt is reported.
        note: Option<Message>,
    },
    /// Stop the agent. The first cause stays.
    Stop(Cause),
    /// The [`Effect::Write`] ended.
    Written(Written),
    /// The policy returned or panicked, so all its operations are dropped.
    Returned,
    /// Answers [`Effect::CloseChildren`]: every sub-agent has finished.
    ChildrenClosed,
}

/// One of the session's operations. At most one runs at a time, but for samples, which run
/// together.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Request {
    /// Append messages, in one write.
    Push(Vec<Message>),
    /// Replace the history with these messages.
    Checkpoint(Vec<Message>),
    /// Run the context middleware, and replace the history with what it returns.
    Context,
    /// Call the model and append its reply.
    Call,
    /// The same, for a policy that dispatches the calls of the reply as soon as it learns of it.
    /// Until that dispatch begins, or this is dropped, the policy is still at work.
    Step,
    /// Call the model and append nothing.
    Sample,
    /// Run the open calls, at most `max` at a time (at least one), and append their results.
    Dispatch {
        /// The limit. A parked call counts.
        max: usize,
    },
}

/// How a context update ended.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ContextEnd {
    /// The history is to stay as it is.
    Same,
    /// The history is to become this.
    Replace(Vec<Message>),
    /// It failed, or was aborted.
    Failed,
}

/// How a tool call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallEnd {
    /// With a result, be it an error or a panic.
    Returned,
    /// Without one, because it was stopped.
    Stopped,
}

/// Whether to take a delivery or await one. To receive, await one and take it in the same poll:
/// a future dropped in between then leaves the delivery queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Receive {
    /// Wait until one is queued, as the policy's wait for input. It ends the current work.
    Ready,
    /// Wait until one is queued, as a tool may. It leaves the current work alone.
    Peek,
    /// Take the next if one is queued. Replies at once, also after a stop.
    Take,
}

/// How a write ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Written {
    /// It is durable.
    Durable,
    /// It failed. It may be durable nevertheless, and then whole.
    Failed,
    /// The journal refused the spawn this write begins with, and wrote nothing: it holds an agent
    /// with this id, or, for a resume, a newer record of the agent than the resume had read. For a
    /// write without a spawn it means what [`Failed`](Self::Failed) does.
    Refused,
}

/// Something the driver must do. The effects of all steps are to be carried out in order.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Journal these entries in one append, then give subscribers their events, then answer with
    /// [`Input::Written`].
    Write(Vec<Item>),
    /// Answer the holder of this ticket. Every ticket taken before [`Effect::Over`] is answered
    /// before it.
    Reply {
        /// The ticket.
        op: Ticket,
        /// The answer.
        reply: Reply,
    },
    /// The input was refused and changed nothing.
    Refused(Error),
    /// The delivery is queued, under this number.
    Queued(DeliveryId),
    /// Ask the call's tool to recover its result, and answer with [`Input::Recovered`]. Another
    /// runtime may be resuming the agent too, so this must only read the journal.
    Recover(CallId),
    /// Drop every [`Effect::Recover`] still running. Their answers no longer matter.
    StopRecovery,
    /// Run the operation's middleware chain and answer with [`Input::ContextEnded`] or
    /// [`Input::ModelEnded`].
    Run(Ticket),
    /// Stop the operation's chain, telling the sub-agents under it `cause`. It still ends with its
    /// input.
    Abort {
        /// The operation.
        op: Ticket,
        /// What its sub-agents are stopped for.
        cause: Cause,
    },
    /// Start a tool call on a task of its own and answer with [`Input::CallEnded`].
    StartCall {
        /// The dispatch.
        dispatch: Ticket,
        /// The call.
        call: CallId,
    },
    /// Stop a tool call, telling the sub-agents under it `cause`. It still ends with its input.
    AbortCall {
        /// The dispatch.
        dispatch: Ticket,
        /// The call.
        call: CallId,
        /// What its sub-agents are stopped for.
        cause: Cause,
    },
    /// The agent is stopped. Stop every sub-agent under it, for this cause.
    Stopped(Cause),
    /// Stop every sub-agent under the agent, for this cause, drop the deliveries still queued, and
    /// answer with [`Input::ChildrenClosed`] once they have finished.
    CloseChildren(Cause),
    /// The agent is over: release its id and tell those who join it. Later requests are still
    /// answered.
    Over {
        /// Its `Finished` entry is durable.
        journaled: bool,
    },
}

/// An [`Entry`] to journal, and where its content comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Item {
    /// The entry.
    pub entry: Entry,
    /// Its content.
    pub source: Source,
}

/// Where the driver finds the content of an [`Item`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// The entry says it all, or the driver holds the rest, as for a spawn or a finish.
    Agent,
    /// What the request with this ticket brought, or its model call returned: the next message or
    /// event not yet written.
    Given(Ticket),
    /// The text this model call streamed before an interrupt cut it off.
    Cut(Ticket),
    /// What the tool call returned.
    Returned {
        /// The dispatch.
        dispatch: Ticket,
        /// The call.
        call: CallId,
    },
    /// For each call, the result its tool recovered, or `unknown outcome` without one.
    Recovered,
    /// The error result `cancelled`.
    Cancelled,
    /// The error result `unknown outcome`.
    Unknown,
    /// This request to interrupt: its note, or the entry that says it happened.
    Interrupt(Ticket),
}

/// The answer to a ticket.
pub type Reply = Result<Outcome, Error>;

/// How a request succeeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// It is done, and durable if it writes.
    Completed,
    /// The delivery was taken from the inbox.
    Took(DeliveryId),
    /// A delivery is queued.
    Ready,
    /// No delivery is queued.
    Empty,
    /// The interrupt stopped work, and is journaled.
    Reported,
    /// The interrupt found no work to stop, or work already interrupted or stopped, or work that
    /// ended before any operation could report it. Or a write failed while it was pending or being
    /// reported: if that was its report, the journal may hold it nevertheless.
    Ignored,
}

/// How a request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Error {
    /// It breaks a history rule.
    Invalid(Invalid),
    /// The agent is stopped.
    Stopped(Cause),
    /// The work was interrupted. The interrupt is journaled.
    Interrupted,
    /// The operation's middleware chain failed.
    Failed,
    /// A write to the journal failed.
    Journal,
    /// The journal already holds an agent with this id.
    AlreadyJournaled,
    /// The agent has moved on since the resume read its journal.
    Stale,
    /// The agent does not run, or its inbox is closed.
    Closed,
    /// The future waiting for it was dropped.
    Dropped,
    /// The agent does not keep parked calls.
    NotKept,
    /// The call is already waiting in a park.
    AlreadyParked,
    /// The call is over or being stopped, or it is not parked.
    CallOver,
    /// The inbox never held this delivery.
    UnknownDelivery,
    /// The ticket is not greater than every one before it.
    UsedTicket,
}
