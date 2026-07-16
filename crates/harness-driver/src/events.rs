//! In-memory event log fed by an [`Observer`] attached to a live harness.
//!
//! Events arrive asynchronously through the [`EventLogObserver`] (which is
//! wired into the harness's
//! [`HarnessBuilder::observer`](harness_core::HarnessBuilder::observer)
//! queue). The log itself is a `VecDeque<Arc<dyn Event>>` guarded by a
//! [`parking_lot::Mutex`]. Writes are O(1); reads clone the deque.
//!
//! The [`LogDestination`] is held in a [`parking_lot::RwLock`] so the
//! builder's [`with_event_destination`](crate::driver::DriverBuilder::with_event_destination)
//! can rebind it without rebuilding the log. Setting `Discard` causes every
//! subsequent push to be skipped (the deque never grows).
//!
//! [`LogDestination`]: crate::sink::LogDestination

use std::collections::VecDeque;
use std::sync::Arc;

use harness_core::Event;
use harness_core::event_bus::Observer;
use parking_lot::Mutex;
use parking_lot::RwLock;

use crate::sink::LogDestination;

pub struct EventLog {
    inner: Mutex<VecDeque<Arc<dyn Event>>>,
    destination: RwLock<LogDestination>,
}

impl EventLog {
    pub fn new(destination: LogDestination) -> Self {
        Self { inner: Mutex::new(VecDeque::new()), destination: RwLock::new(destination) }
    }

    pub fn push(&self, ev: Arc<dyn Event>) {
        let dest = self.destination.read().clone();
        if matches!(dest, LogDestination::Discard) {
            return;
        }
        if matches!(dest, LogDestination::Stdout | LogDestination::Stderr | LogDestination::File(_))
        {
            let line =
                serde_json::to_string(&ev).unwrap_or_else(|_| "<unserializable event>".to_string());
            dest.write_line(&line);
        }
        self.inner.lock().push_back(ev);
    }

    pub fn snapshot(&self) -> Vec<Arc<dyn Event>> {
        self.inner.lock().iter().cloned().collect()
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
    }

    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().is_empty()
    }

    pub fn destination(&self) -> LogDestination {
        self.destination.read().clone()
    }

    pub fn set_destination(&self, dest: LogDestination) {
        *self.destination.write() = dest;
    }
}

pub struct EventLogObserver {
    log: Arc<EventLog>,
}

impl EventLogObserver {
    pub fn new(log: Arc<EventLog>) -> Self {
        Self { log }
    }

    pub fn log(&self) -> Arc<EventLog> {
        self.log.clone()
    }
}

#[async_trait::async_trait]
impl Observer for EventLogObserver {
    async fn observe_arc(&self, event: Arc<dyn Event>) {
        self.log.push(event);
    }
}
