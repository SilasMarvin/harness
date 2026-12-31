//! The durable events that say what a policy serves and how each serve ended, and what a resumed
//! [`Service`](crate::Service) reads back from them.

use std::sync::Arc;

use futures::StreamExt;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Limit;
use harness_core::Message;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::event::CustomEvent;
use serde::Deserialize;
use serde::Serialize;

use crate::Start;
use crate::start;

/// Durable custom event a [`Service`](crate::Service) records when a serve begins: before it
/// appends the deliveries of the serve, or before it goes on with input its history already holds.
/// A resumed service reads it to tell input to serve from input whose requesters are gone, since a
/// journal may have removed the messages themselves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Serving {
    /// The deliveries served.
    #[serde(default)]
    pub deliveries: Vec<DeliveryId>,
    /// All the input the model has yet to answer came with requests.
    pub requests_only: bool,
    /// The service started with this input, so its messages precede this event.
    #[serde(default)]
    pub at_start: bool,
}

impl CustomEvent for Serving {
    const KIND: &'static str = "harness_policies.service.serving";
}

/// Durable custom event a [`Service`](crate::Service) records when a serve ends, and a
/// [`Collaborative`](crate::Collaborative) when it stops to wait or to finish. Both record one of
/// its own for a delivery whose message the history cannot hold; the rest of a serve goes on.
///
/// To follow a delivery, subscribe before sending it and compare the [`DeliveryId`] its `send`
/// returned with [`deliveries`](Self::deliveries): the first event naming it says how it ended. If
/// the agent's [`AgentFinished`](harness_core::event::AgentFinished) comes first, the agent stopped
/// before the serve ended or began.
///
/// A subscription that overflows can lose this event too. After a
/// [`Lagged`](harness_core::event::Lagged), and after a restart, read the agent's records instead
/// ([`Journal::load`](harness_core::Journal::load),
/// [`Record::custom`](harness_core::Record::custom)): this event is there, whatever the
/// subscription lost, before a subscriber can be sent it. With none for a delivery, the agent has
/// yet to end the serve, or its run stopped first. A resumed service then ends the serve, naming
/// the same deliveries. A delivery whose message was not journaled when the run stopped is lost, as
/// the rest of an inbox is, and no event names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Served {
    /// The deliveries served, in the order they were received. Input an agent was spawned or
    /// resumed with is no delivery, so a serve of only that names none.
    pub deliveries: Vec<DeliveryId>,
    /// How the serve ended.
    pub end: ServeEnd,
}

impl CustomEvent for Served {
    const KIND: &'static str = "harness_policies.served";
}

/// How a serve ended. One that a cancel, a shutdown or a journal failure stopped has no end: the
/// agent finishes instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServeEnd {
    /// The policy answered.
    Answered {
        /// Why the model stopped; `None` if the answer is not the model's latest reply.
        stop: Option<StopReason>,
    },
    /// The policy failed.
    Failed {
        /// The error, as text.
        error: String,
        /// The stop reason, for an [`Error::UnexpectedStop`].
        stop: Option<StopReason>,
        /// The limit, for an [`Error::BudgetExceeded`].
        limit: Option<Limit>,
    },
    /// An interrupt stopped it.
    Interrupted,
    /// A resumed [`Service`](crate::Service) did not go on with it: only requests brought the
    /// input, and their requesters were in the process that stopped.
    Skipped,
}

impl ServeEnd {
    /// How a serve whose policy returned `result` ended; `None` if the agent was stopped.
    fn of(result: &Result<Arc<Message>>, session: &Session) -> Option<Self> {
        let error = match result {
            Ok(answer) => {
                let reply = session.last_reply().map(|reply| &reply.outcome);
                let reply = reply.filter(|reply| Arc::ptr_eq(&reply.message, answer));
                return Some(Self::Answered { stop: reply.map(|reply| reply.stop.clone()) });
            }
            Err(error) => error,
        };
        let (mut stop, mut limit) = (None, None);
        match error {
            Error::Interrupted => return Some(Self::Interrupted),
            Error::Cancelled | Error::ShutDown | Error::Journal(_) | Error::HeldElsewhere(_) => {
                return None;
            }
            Error::UnexpectedStop(reason) => stop = Some(reason.clone()),
            Error::BudgetExceeded { limit: exceeded, .. } => limit = Some(exceeded.clone()),
            _ => {}
        }
        Some(Self::Failed { error: error.to_string(), stop, limit })
    }
}

/// Record that the serve of `deliveries` ended with `result`, unless the agent was stopped.
pub(crate) async fn record_end(
    session: &Session,
    deliveries: Vec<DeliveryId>,
    result: &Result<Arc<Message>>,
) -> Result<()> {
    match ServeEnd::of(result, session) {
        Some(end) => session.cx().record(&Served { deliveries, end }).await,
        None => Ok(()),
    }
}

/// Whether the agent's records say how the work that made its newest model call ended.
pub(crate) async fn latest_call_has_ended(session: &Session) -> Result<bool> {
    let mut records = session.records();
    let mut ended = false;
    while let Some(record) = records.next().await {
        let record = record?;
        if let Some(served) = record.custom::<Served>() {
            served?;
            ended = true;
        } else if matches!(&*record.event, Event::ModelCallCompleted(_)) {
            ended = false;
        }
    }
    Ok(ended)
}

/// What earlier runs of a service left, as their records say.
#[derive(Default)]
pub(crate) struct Left {
    /// The deliveries of a serve that has no end, but for those whose messages were lost.
    pub(crate) open: Option<Vec<DeliveryId>>,
    /// Only requests brought the input the model has yet to answer.
    pub(crate) requests_only: bool,
    /// The serve that made the newest reply ended in something other than an answer.
    pub(crate) rejected: bool,
}

impl Left {
    /// Read the records of `session`'s agent, which this run has added only its start to.
    ///
    /// A journal may have removed any message, interrupt and checkpoint before the newest
    /// checkpoint. The events of this module stay, so they decide, and messages only where they
    /// cannot have been removed. Where that leaves in doubt whether input came with requests only,
    /// it is input to serve: an answer to nobody costs less than a prompt nobody answers.
    pub(crate) async fn read(session: &Session) -> Result<Self> {
        let ends_in_reply = matches!(start(session), Start::Answered(_) | Start::Failed(_));
        let mut records = session.records();
        let mut left = Self::default();
        let mut serving = Mark::default();
        // Whether a serve ended since the newest reply.
        let mut judged = false;
        while let Some(record) = records.next().await {
            let record = record?;
            if let Some(begun) = record.custom::<Serving>() {
                let begun = begun?;
                serving = Mark { before: left.requests_only, ..Mark::default() };
                left.requests_only = begun.requests_only;
                serving.to_append = if begun.at_start { 0 } else { begun.deliveries.len() };
                left.open = Some(begun.deliveries);
            } else if let Some(served) = record.custom::<Served>() {
                let Served { deliveries, end } = served?;
                left.requests_only |= end == ServeEnd::Skipped;
                if !std::mem::replace(&mut judged, true) {
                    left.rejected = !matches!(end, ServeEnd::Answered { .. });
                }
                let open = left.open.take().unwrap_or_default();
                let rest: Vec<_> =
                    open.iter().filter(|id| !deliveries.contains(id)).copied().collect();
                // One that names some of the deliveries is of those that could not be appended.
                match rest.is_empty() || rest.len() == open.len() {
                    true => serving = Mark::default(),
                    false => left.open = Some(rest),
                }
            }
            match &*record.event {
                Event::AgentSpawned(_) => serving.runs += 1,
                Event::MessageAppended(appended) if appended.message.role == Role::User => {
                    match serving.runs {
                        0 => serving.messages += 1,
                        _ => serving.maybe_seeded = true,
                    }
                }
                Event::ContextCheckpoint(_) => {
                    serving.checkpointed = true;
                    serving.maybe_seeded |= serving.runs > 0;
                }
                Event::ModelCallCompleted(call) if call.turn.is_some() => {
                    serving.replied = true;
                    judged = false;
                    left.rejected = false;
                }
                _ => {}
            }
        }
        let appended = match serving.checkpointed {
            false => serving.messages.min(serving.to_append),
            // The history ends in the reply it ended in before the serve began.
            true if ends_in_reply && !serving.replied => 0,
            true => serving.to_append,
        };
        if appended < serving.to_append {
            left.open.iter_mut().for_each(|open| open.truncate(appended));
            if appended == 0 {
                left = Self { open: None, requests_only: serving.before, ..left };
            }
        }
        // This run is one of them, and what it was seeded with is not restored input.
        if serving.runs > 1 && serving.maybe_seeded {
            left.requests_only = false;
        }
        Ok(left)
    }
}

/// What the records after the newest event of this module say.
#[derive(Default)]
struct Mark {
    /// How many messages were to follow it.
    to_append: usize,
    /// What [`Left::requests_only`] was before it.
    before: bool,
    /// User messages its run appended after it that are still in the journal.
    messages: usize,
    /// Its run appended a reply after it.
    replied: bool,
    /// A checkpoint follows it, so messages after it may have been removed.
    checkpointed: bool,
    /// Runs started since.
    runs: usize,
    /// One of those runs may have been seeded.
    maybe_seeded: bool,
}
