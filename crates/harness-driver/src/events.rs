//! Output-only event observer wired into the session's harness.
//!
//! This module exists to back the destination-writing observer that
//! the session installs on the harness at construction time. The
//! observer is private to the crate; callers never construct it
//! directly.
//!
//! `EventLog` is output-only: the observer writes each event to the
//! configured destination (Stdout/Stderr/File) when one is
//! configured and records `SinkError`s on write failure. It does
//! not retain events in memory; `EventStream` is the sole in-memory
//! retention owner.

use std::sync::Arc;

use harness_core::Event;
use harness_core::event_bus::Observer;

use crate::sink::LogDestination;
use crate::sink::SinkErrorSink;

/// Output destination held by the session-internal observer.
///
/// `EventLog` exists only to hold the destination and the
/// `SinkErrorSink` so the observer wiring remains a single
/// session-internal struct. The observer writes each event to the
/// configured destination when one is set; otherwise the event is
/// discarded. `EventStream` is the sole in-memory retention owner;
/// `EventLog` does not store events.
pub struct EventLog {
    destination: LogDestination,
    sink_errors: SinkErrorSink,
}

impl EventLog {
    /// Construct an output-only log with the supplied destination.
    /// Internal-only — callers go through
    /// [`crate::session::DriverSessionBuilder`].
    pub(crate) fn new(destination: LogDestination, sink_errors: SinkErrorSink) -> Self {
        Self { destination, sink_errors }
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
                self.sink_errors.record(crate::sink::SinkError {
                    destination: self.destination.clone(),
                    error: e,
                });
            }
        }
    }
}

/// Observer that forwards every event into an [`EventLog`]'s
/// destination. Private in-crate — the session owns one instance per
/// `BuiltSession` and no public surface lets a caller attach it to a
/// different log.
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
