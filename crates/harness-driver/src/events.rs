//! In-memory event log fed by an [`Observer`] attached to a live harness.
//!
//! This module exists to back the legacy `events()` accessor on
//! [`crate::session::DriverSession`] — the Phase 4 plan will eventually
//! remove the legacy accessor and the in-memory deque, but until then
//! Phase 3 keeps the same shape (a `VecDeque<Arc<dyn Event>>` guarded
//! by a [`parking_lot::Mutex`]) and just makes the construction and
//! destination-mutation paths private to the crate.
//!
//! The log is written to by an internal [`EventLogObserver`] wired
//! into the harness builder at session construction time. Callers no
//! longer construct the log or the observer directly — the session
//! always installs the pair so the observer and the log cannot be
//! mismatched.
//!
//! The destination is fixed at construction. Subsequent attempts to
//! rebind it are rejected with a panic so a misuse is loud rather than
//! silently re-routing events.
//!
//! [`Observer`]: harness_core::event_bus::Observer

use std::collections::VecDeque;
use std::sync::Arc;

use harness_core::Event;
use harness_core::event_bus::Observer;
use parking_lot::Mutex;

use crate::sink::LogDestination;
use crate::sink::SinkErrorSink;

/// In-memory event log fed by an [`EventLogObserver`].
///
/// `EventLog` is private-in-crate: callers construct it via
/// [`crate::session::DriverSession`] and inspect it through the
/// session's `events()` accessor. Public exposure would invite a
/// caller to attach an observer to one harness and a log to a
/// different driver — the exact mismatch Phase 3 closes.
pub struct EventLog {
    inner: Mutex<VecDeque<Arc<dyn Event>>>,
    destination: LogDestination,
    sink_errors: SinkErrorSink,
}

impl EventLog {
    /// Construct a log with the supplied destination. Internal-only —
    /// callers go through [`crate::session::DriverSessionBuilder`].
    pub(crate) fn new(destination: LogDestination, sink_errors: SinkErrorSink) -> Self {
        Self { inner: Mutex::new(VecDeque::new()), destination, sink_errors }
    }

    pub(crate) fn push(&self, ev: Arc<dyn Event>) {
        if matches!(self.destination, LogDestination::Discard) {
            return;
        }
        if matches!(
            self.destination,
            LogDestination::Stdout | LogDestination::Stderr | LogDestination::File(_)
        ) {
            let line =
                serde_json::to_string(&ev).unwrap_or_else(|_| "<unserializable event>".to_string());
            if let Err(e) = self.destination.write_line(&line) {
                tracing::warn!(error = %e, destination = ?self.destination, "sink write failed");
                self.sink_errors
                    .record(crate::sink::SinkError { destination: self.destination.clone(), error: e });
            }
        }
        self.inner.lock().push_back(ev);
    }

    /// Snapshot of every event the log has retained. Retained for
    /// the Phase 3 `events()` accessor and possible future restart
    /// diagnostics; Phase 4 removed the legacy accessor and the
    /// method is now unused in the in-workspace code. The accessor
    /// is preserved in case a Phase 5+ diagnostic path needs it.
    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> Vec<Arc<dyn Event>> {
        self.inner.lock().iter().cloned().collect()
    }

    /// Number of events currently in the log. Same rationale as
    /// [`Self::snapshot`] -- preserved for possible future
    /// diagnostics, unused today.
    #[allow(dead_code)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().len()
    }
}

/// Observer that forwards every event into an [`EventLog`]. Private
/// in-crate — the session owns one instance per `DriverSession` and
/// no public surface lets a caller attach it to a different log.
pub(crate) struct EventLogObserver {
    log: Arc<EventLog>,
}

impl EventLogObserver {
    pub(crate) fn new(log: Arc<EventLog>) -> Self {
        Self { log }
    }
}

#[async_trait::async_trait]
impl Observer for EventLogObserver {
    async fn observe_arc(&self, event: Arc<dyn Event>) {
        self.log.push(event);
    }
}
