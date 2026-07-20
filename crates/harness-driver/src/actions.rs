//! Typed outcomes for driver actions (`send` / `request_cancel`).
//!
//! Phase 5 makes the driver action surface honest: `send` is
//! asynchronous and returns once the mailbox has accepted the delivery
//! ([`DeliveryOutcome::Accepted`] — harness-only mode) or has been
//! synchronously enqueued for delivery through the existing
//! awaiting the mailbox directly (Round 2 fix #2)
//! mode). `request_cancel` is synchronous and reports whether a live
//! agent was resolved.
//!
//! The outcomes are typed so callers can distinguish "delivered" from
//! "agent no longer live" from "mailbox closed mid-flight" without
//! string-matching error messages. The previous driver surface
//! returned `anyhow::Result<()>` for both, collapsing every failure
//! mode into a single channel; Phase 5 un-collapses them.

use std::sync::Arc;
use std::sync::PoisonError;

use harness_core::event_envelope::ObservedEvent;

/// Outcome of an awaited [`crate::BuiltSession::send`] call.
///
/// Round 2 fix #2: the previous `Bridged` variant documented the
/// TUI-mode "synchronous enqueue" fallback while
/// `frontend_tui::HarnessBridge::send` was fire-and-forget. The
/// bridge has been upgraded to await the mailbox directly; both
/// modes now return [`DeliveryOutcome::Accepted`] on successful
/// mailbox acceptance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// The mailbox accepted the delivery. The
    /// `Address::send(Signal::Deliver(...))` future resolved with
    /// `Ok(())` before `send` returned. Backpressure is honoured;
    /// the caller knows the delivery landed in the agent's inbox.
    /// Identical semantics for harness-only and TUI modes after
    /// the Round 2 bridge upgrade.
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
    /// Reserved for Phase 6 (session-owned shutdown). The variant
    /// exists today so the public shape matches the long-term spec;
    /// `send` will produce it once Phase 6 wires the session shutdown
    /// signal into the harness's cancellation token.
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
///
/// The only current source is a poisoned mutex on the session's
/// internal tracking state (the finished-agent set). A real I/O
/// error from a future real-terminal backend would land here too,
/// but Phase 5 has no such path; the `TestBackend` the harness-driver
/// configures is infallible at the type level.
#[derive(Debug)]
pub enum ActionError {
    /// The session's internal tracking state was poisoned. The caller
    /// cannot retry; this is a logic bug in the driver or in a
    /// test that panicked while holding the lock.
    StatePoisoned,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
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
/// - [`DriverError::ErrorsObserved`] — the requested range is
///   entirely alive and contained error-tagged events.
/// - [`DriverError::IncompleteHistory`] — the requested range is
///   NOT entirely alive; the helper cannot certify "no errors" and
///   surfaces the gap instead.
///
/// Round 2 fix #7: the previous implementation returned
/// `Ok(())` on a `CursorExpired` outcome (treating the gapped
/// range as a non-failure), which is exactly the fail-open defect
/// a consequence-based assertion must not have. Incomplete-history
/// outcomes now propagate as a typed `DriverError` variant.
#[derive(Debug)]
pub enum DriverError {
    /// One or more error-tagged events were observed in the stream
    /// since the supplied checkpoint sequence number. The vector holds
    /// every offending [`ObservedEvent`] in sequence order so the
    /// caller can inspect the events without walking the stream
    /// themselves.
    ///
    /// "Error-tagged" is defined narrowly (mirroring
    /// `docs/harness-driver-bugs-and-wishlist.md` decision #4):
    /// - [`harness_core::AgentFinished`] events whose `error` field
    ///   is `Some(_)`.
    /// - [`harness_core::ToolCallCompleted`] events whose
    ///   `is_error` field is `true`.
    ///
    /// A `text_delta` event carrying an "Error: ..." payload is
    /// **not** classified as an error event by this helper; the
    /// stream's `events_since` + manual `downcast_ref` walk remains
    /// the canonical way to inspect text payloads.
    ErrorsObserved {
        events: Vec<Arc<ObservedEvent>>,
    },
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
/// Round 2 fix #7: this enum is the typed counterpart of the
/// `events_since` outcomes. `CursorExpired` means the requested
/// range references events that have been dropped from bounded
/// retention; `Lagged` means a broadcast-channel lag (or bounded
/// overflow) has been queued on the stream and the helper cannot
/// observe the dropped events in the gapped range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncompleteHistoryReason {
    /// The cursor was below `oldest_alive` — the events the caller
    /// was asking about have already been dropped from bounded
    /// retention.
    CursorExpired {
        /// The smallest sequence still alive on the stream.
        oldest_alive: harness_core::Sequence,
        /// The cursor the caller passed. The events at and after
        /// `requested` may have been dropped.
        requested: harness_core::Sequence,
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
                write!(f, "{n} error-tagged event{} observed since checkpoint", if n == 1 { "" } else { "s" })
            }
            Self::IncompleteHistory { reason } => match reason {
                IncompleteHistoryReason::CursorExpired { oldest_alive, requested } => {
                    write!(
                        f,
                        "history is incomplete: cursor {requested} is below oldest_alive {oldest_alive}",
                    )
                }
                IncompleteHistoryReason::Lagged { from, to } => {
                    write!(
                        f,
                        "history is incomplete: pending lag range [{from}, {to}]",
                    )
                }
            },
        }
    }
}

impl std::error::Error for DriverError {}
