//! Typed outcomes for driver actions (`send` / `request_cancel`).
//!
//! `send` awaits mailbox acceptance in harness-only mode and the frontend
//! bridge's completion in TUI mode. Both modes expose the same typed outcome
//! matrix. `request_cancel` remains synchronous and reports whether a live
//! agent was resolved.

use std::sync::Arc;
use std::sync::PoisonError;

use harness_core::event_envelope::ObservedEvent;

use crate::stream::EventCursor;

/// Outcome of an awaited [`crate::BuiltSession::send`] call.
///
/// `Accepted` means the target inbox accepted one signal. The TUI bridge
/// waits for its serial drain task to report that same inbox push, so the
/// outcome has the same meaning in both session modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// The target inbox accepted the signal. The acceptance is an inbox
    /// queue operation; it does not mean the agent has processed the signal.
    Accepted,
    /// The agent is not in the live map. Either the id was never
    /// spawned through this harness, or the agent has already
    /// finished. `send` did not touch the harness mailbox; no signal
    /// was dispatched.
    UnknownAgent,
    /// The agent's mailbox was closed mid-flight. `Address::send`
    /// returned `Err(Error::Closed)` — the inbox accepted the closure
    /// signal but refused the delivery. This can happen when the
    /// owning `AgentHandle` is dropped between the live-map lookup
    /// and the mailbox push.
    MailboxClosed,
    /// The session is shutting down; the send was not dispatched.
    ShuttingDown,
}

/// Outcome of a synchronous
/// [`crate::BuiltSession::request_cancel`] call.
///
/// The session tracks finished agent ids via the broadcast bus, so
/// the three variants distinguish "id was never spawned through this
/// harness" from "id was once live and has now finished" from "id is
/// currently live".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Cancel signal dispatched to a live agent. The agent's
    /// `CancellationToken` is now cancelled.
    Requested,
    /// The agent is not in the live map AND the session never observed
    /// an `AgentFinished` event for it. The id was never spawned
    /// through this harness (or any harness whose broadcast the
    /// session subscribed to).
    UnknownAgent,
    /// The agent has already finished. The cancel is a no-op; the
    /// `CancellationToken` was dropped when the join task removed the
    /// agent from the live map. The session observed an
    /// `AgentFinished` event for this id via the broadcast bus.
    AlreadyFinished,
}

/// Errors that abort a `send` / `request_cancel` call before the
/// outcome can be determined.
#[derive(Debug)]
pub enum ActionError {
    /// The TUI bridge queue or its completion drain is unavailable.
    BridgeUnavailable,
    /// The session's internal tracking state was poisoned. The caller
    /// cannot retry; this is a logic bug in the driver or in a test that
    /// panicked while holding the lock.
    StatePoisoned,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BridgeUnavailable => write!(f, "frontend bridge unavailable"),
            Self::StatePoisoned => write!(f, "harness-driver internal state was poisoned"),
        }
    }
}

impl std::error::Error for ActionError {}

/// Bridge any `PoisonError<T>` from any of this crate's mutexes into
/// the typed [`ActionError::StatePoisoned`] variant. Lets call sites
/// use `?` to propagate lock failures without a manual `match`.
impl<T> From<PoisonError<T>> for ActionError {
    fn from(_: PoisonError<T>) -> Self {
        Self::StatePoisoned
    }
}

/// Errors surfaced by [`crate::session::BuiltSession::assert_no_errors_since`]
/// and the matching per-view helpers
/// ([`crate::session::HarnessSession::assert_no_errors_since`],
/// [`crate::session::TuiSession::assert_no_errors_since`]).
///
/// The enum carries the two outcomes a correctness-oriented caller
/// needs to distinguish:
///
/// - [`DriverError::ErrorsObserved`] — the requested range is entirely alive and contained
///   error-tagged events.
/// - [`DriverError::IncompleteHistory`] — the requested range is NOT entirely alive; the helper
///   cannot certify "no errors" and surfaces the gap instead.
#[derive(Debug)]
pub enum DriverError {
    /// One or more error-tagged events were observed in the stream
    /// since the supplied checkpoint. The vector holds every
    /// offending [`ObservedEvent`] in sequence order so the caller
    /// can inspect the events without walking the stream themselves.
    ///
    /// "Error-tagged" is defined narrowly:
    /// - [`harness_core::AgentFinished`] events whose `error` field is `Some(_)`.
    /// - [`harness_core::ToolCallCompleted`] events whose `is_error` field is `true`.
    ///
    /// A `text_delta` event carrying an "Error: ..." payload is
    /// **not** classified as an error event by this helper; the
    /// stream's `events_after` + manual `downcast_ref` walk remains
    /// the canonical way to inspect text payloads.
    ErrorsObserved { events: Vec<Arc<ObservedEvent>> },
    /// The requested range is not entirely alive in the stream. The
    /// helper cannot certify "no errors" because error events may
    /// have been dropped from retention (or have not yet been
    /// delivered through the stream). The variant carries the typed
    /// reason so callers can re-anchor or surface the gap to the
    /// user.
    ///
    /// See [`IncompleteHistoryReason`] for the two cases the
    /// harness-driver distinguishes.
    IncompleteHistory { reason: IncompleteHistoryReason },
}

/// Reason an `assert_no_errors_since` request landed on incomplete
/// history.
///
/// `CursorExpired` means the supplied cursor references events
/// that have been dropped from bounded retention; `Lagged` means a
/// broadcast-channel lag (or bounded overflow) has been queued on
/// the stream and the helper cannot observe the dropped events in
/// the gapped range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncompleteHistoryReason {
    /// The cursor referenced events that have been dropped from
    /// bounded retention.
    CursorExpired {
        /// The smallest sequence still alive on the stream.
        oldest_alive: harness_core::Sequence,
        /// The cursor the caller passed. The events after
        /// `requested` may have been dropped.
        requested: EventCursor,
    },
    /// The stream has queued a `Lagged { from, to }` range that
    /// overlaps the requested checkpoint range. Pending lag ranges
    /// are stored on the stream and visible via the next
    /// `wait_for(_)` / `take_one_outcome` call.
    Lagged {
        /// First seq in the gapped range.
        from: harness_core::Sequence,
        /// Last seq in the gapped range.
        to: harness_core::Sequence,
    },
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ErrorsObserved { events } => {
                let n = events.len();
                write!(
                    f,
                    "{n} error-tagged event{} observed since checkpoint",
                    if n == 1 { "" } else { "s" }
                )
            }
            Self::IncompleteHistory { reason } => match reason {
                IncompleteHistoryReason::CursorExpired { oldest_alive, requested } => {
                    let requested_desc = match requested {
                        EventCursor::Start => "Start".to_string(),
                        EventCursor::After(seq) => format!("After({seq})"),
                    };
                    write!(
                        f,
                        "history is incomplete: cursor {requested_desc} is below oldest_alive {oldest_alive}",
                    )
                }
                IncompleteHistoryReason::Lagged { from, to } => {
                    write!(f, "history is incomplete: pending lag range [{from}, {to}]",)
                }
            },
        }
    }
}

impl std::error::Error for DriverError {}
