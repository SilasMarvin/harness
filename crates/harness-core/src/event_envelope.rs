//! Sequenced envelope and typed stream outcomes for harness observers.
//!
//! Phase 2.5 promotes the sequence number on [`ObservedEvent`] to the
//! bus's [`Sequence`] counter: every dispatched event receives exactly
//! one bus-allocated `Sequence` value, and that value is the canonical
//! event identity shared by [`crate::journal::Record::seq`] and the
//! [`EventStreamOutcome::Lagged`] range. The envelope pairs that
//! sequence with the existing [`Event`] trait object so downstream
//! consumers can iterate history by cursor instead of by polling for a
//! length that may change between reads.
//!
//! # Sequence numbering
//!
//! [`Sequence`] is a `u64` allocated by [`crate::event_bus::EventBus`]
//! at dispatch time using a single-writer atomic. The same counter is
//! the source of `Record::seq` for journal appends, so the value on a
//! persisted record and the value on a stream-side [`ObservedEvent`]
//! for the same dispatched event are equal by construction. There is
//! no second sequence source and no stream-local counter; the stream
//! surfaces whatever the bus emits.
//!
//! # Restart stability
//!
//! A fresh process seeds its bus atomic from the journal's highest
//! persisted `Record::seq` via
//! [`crate::journal::Journal::max_seq`] before constructing the bus,
//! so the first record appended after a process restart has
//! `seq == max(prior seq) + 1`. Journals whose `max_seq` returns
//! `Ok(None)` (the default) fall back to `seq == 0` for the first
//! dispatch — they opt out of rehydration cleanly.
//!
//! # Gap outcomes vs. synthetic events
//!
//! [`EventStreamOutcome::Lagged`] is the typed surface for any gap
//! observed while delivering events: broadcast-channel lag in
//! `Harness::subscribe()` and bounded-queue overflow inside a
//! stream. The `from` / `to` values are bus-allocated [`Sequence`]
//! values, identical to the ones that would have appeared on the
//! dropped envelopes. No synthetic application `Event` is inserted for
//! a gap; consumers either observe a real event through
//! [`EventStreamOutcome::Event`] or observe a gap through
//! [`EventStreamOutcome::Lagged`].
//!
//! [`Event`]: crate::event::Event

use std::sync::Arc;

use crate::event::Event;

/// Monotonic sequence number attached to every observed event.
///
/// `Sequence` is `u64` allocated by [`crate::event_bus::EventBus`] — it
/// is the **only** source of event identity in the harness. The bus
/// allocates it at the same instant it appends to the journal and
/// broadcasts the envelope, so [`ObservedEvent::sequence`] and the
/// matching [`crate::journal::Record::seq`] are always equal. Restart
/// stability is achieved by seeding the bus atomic from
/// [`crate::journal::Journal::max_seq`] on `HarnessBuilder::try_build`.
pub type Sequence = u64;

/// A pair of `(sequence, event)` delivered to a consumer. The
/// `sequence` field is the bus-allocated [`Sequence`] for the
/// dispatched event; it is identical to the [`crate::journal::Record::seq`]
/// value persisted by the bus and to the `to` field of a
/// [`EventStreamOutcome::Lagged`] range that covers this event.
///
/// Two consumers on the same `Arc<Harness>` observe the same
/// `sequence` value for the same dispatched event because both receive
/// the same bus-allocated envelope.
#[derive(Debug, Clone)]
pub struct ObservedEvent {
    pub sequence: Sequence,
    pub event: Arc<dyn Event>,
}

/// Outcome of a single read against an event stream.
///
/// Three cases:
///
/// - [`EventStreamOutcome::Event`]: a real event with its bus-allocated
///   sequence number. Callers can update their cursor to `event.sequence`
///   and continue.
/// - [`EventStreamOutcome::Lagged`]: the stream observed a gap. `from`
///   is the first bus-allocated [`Sequence`] value the stream missed;
///   `to` is the last. The next observed event will have sequence
///   `to + 1` or later. The values are bus-anchored: they are the same
///   numbers that would have appeared on the dropped envelopes, so a
///   caller can use them as cursor anchors against the journal.
///   Callers that need to detect a gap must observe this variant
///   explicitly; it is never silently converted to a timeout or an
///   empty queue.
/// - [`EventStreamOutcome::Closed`]: the stream is closed and will
///   produce no further events or gaps.
#[derive(Debug)]
pub enum EventStreamOutcome {
    Event(ObservedEvent),
    Lagged { from: Sequence, to: Sequence },
    Closed,
}

impl EventStreamOutcome {
    /// Returns the sequence number associated with this outcome, when
    /// the outcome carries one. `Event` returns its event's sequence;
    /// `Lagged` returns the high-water `to`; `Closed` returns `None`.
    pub fn sequence(&self) -> Option<Sequence> {
        match self {
            EventStreamOutcome::Event(ev) => Some(ev.sequence),
            EventStreamOutcome::Lagged { to, .. } => Some(*to),
            EventStreamOutcome::Closed => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_sequence_extracts_event_or_lagged_to() {
        let ev = ObservedEvent { sequence: 7, event: Arc::new(crate::event::Unknown {
            agent: crate::id::AgentId::alloc(),
            tag: "unknown".into(),
            data: serde_json::Value::Null,
        }) };
        assert_eq!(EventStreamOutcome::Event(ev.clone()).sequence(), Some(7));
        assert_eq!(
            EventStreamOutcome::Lagged { from: 3, to: 5 }.sequence(),
            Some(5),
        );
        assert_eq!(EventStreamOutcome::Closed.sequence(), None);
    }
}
