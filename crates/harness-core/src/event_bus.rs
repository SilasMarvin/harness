//! Event bus: fans every event out to per-observer queues and a broadcast channel for
//! subscribers. It never journals; the runtime journals durable events before emitting them.
//!
//! Per-observer queues are bounded. On overflow a queue drops its oldest telemetry event, or its
//! oldest event when it holds only durable ones, so a slow observer keeps lifecycle and message
//! events for as long as it has telemetry to lose. The observer then receives an
//! [`ObserverLagged`] counting the dropped events before the events that survived. Agents never
//! block on an observer.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;

use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::event::Event;
use crate::event::ObserverLagged;

/// Receives every event in the runtime, in each agent's order, on its own task. A slow observer
/// never blocks agents: when its queue overflows it misses events, telemetry before durable
/// events and oldest first, and receives an [`ObserverLagged`] saying how many.
#[async_trait::async_trait]
pub trait Observer: Send + Sync {
    /// Handle one event.
    async fn observe(&self, event: &dyn Event);
}

/// Bounded FIFO queue feeding one observer task.
pub(crate) struct ObserverQueue {
    state: parking_lot::Mutex<QueueState>,
    notify: Notify,
    cap: usize,
}

struct QueueState {
    events: VecDeque<Arc<dyn Event>>,
    /// Events dropped since the observer last received a lag marker.
    dropped: u64,
    closed: bool,
}

impl ObserverQueue {
    pub(crate) fn new(cap: NonZeroUsize) -> Self {
        Self {
            state: parking_lot::Mutex::new(QueueState {
                events: VecDeque::with_capacity(cap.get() + 1),
                dropped: 0,
                closed: false,
            }),
            notify: Notify::new(),
            cap: cap.get(),
        }
    }

    /// Returns whether an event, possibly `ev` itself, was dropped to make room.
    pub(crate) fn push(&self, ev: Arc<dyn Event>) -> bool {
        let mut state = self.state.lock();
        state.events.push_back(ev);
        let overflow = state.events.len() > self.cap;
        if overflow {
            let victim = state.events.iter().position(|e| !e.durable()).unwrap_or(0);
            state.events.remove(victim);
            state.dropped += 1;
        }
        drop(state);
        self.notify.notify_one();
        overflow
    }

    /// Stops accepting events; the observer still receives the ones already queued.
    pub(crate) fn close(&self) {
        self.state.lock().closed = true;
        self.notify.notify_one();
    }

    /// The next event, or `None` once the queue is closed and drained.
    pub(crate) async fn recv(&self) -> Option<Arc<dyn Event>> {
        loop {
            let notified = self.notify.notified();
            {
                let mut state = self.state.lock();
                if state.dropped > 0 {
                    let dropped = std::mem::take(&mut state.dropped);
                    return Some(Arc::new(ObserverLagged { dropped }));
                }
                if let Some(ev) = state.events.pop_front() {
                    return Some(ev);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

pub(crate) struct EventBus {
    pub(crate) observers: Vec<(Arc<ObserverQueue>, JoinHandle<()>)>,
    pub(crate) broadcast: tokio::sync::broadcast::Sender<Arc<dyn Event>>,
    /// Cancelled once no more events will be emitted.
    pub(crate) stop: CancellationToken,
}

impl EventBus {
    /// Delivers events until `stop` fires or every sender is gone, then delivers what is still
    /// queued and waits for each observer to drain its queue.
    pub(crate) async fn run(self, mut rx: mpsc::UnboundedReceiver<Arc<dyn Event>>) {
        loop {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => {
                    while let Ok(ev) = rx.try_recv() {
                        self.deliver(ev);
                    }
                    break;
                }
                ev = rx.recv() => match ev {
                    Some(ev) => self.deliver(ev),
                    None => break,
                },
            }
        }
        for (queue, _) in &self.observers {
            queue.close();
        }
        for (_, task) in self.observers {
            let _ = task.await;
        }
    }

    fn deliver(&self, ev: Arc<dyn Event>) {
        let _ = self.broadcast.send(ev.clone());
        for (queue, _) in &self.observers {
            queue.push(ev.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::AgentFinished;
    use crate::id::AgentId;

    fn ev() -> Arc<dyn Event> {
        Arc::new(AgentFinished {
            agent: AgentId::new(),
            message: None,
            error: None,
            cancel_cause: None,
        })
    }

    fn lag_count(ev: &Arc<dyn Event>) -> Option<u64> {
        let lagged = ev.as_any().downcast_ref::<ObserverLagged>()?;
        assert_eq!(ev.agent(), None);
        Some(lagged.dropped)
    }

    fn cap(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn push_within_cap_preserves_order_no_markers() {
        let q = ObserverQueue::new(cap(4));
        let pushed: Vec<_> = (0..3).map(|_| ev()).collect();
        for e in &pushed {
            assert!(!q.push(e.clone()));
        }
        for e in &pushed {
            assert!(Arc::ptr_eq(&q.recv().await.unwrap(), e));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overflow_drops_oldest_and_reports_the_gap_first() {
        let q = ObserverQueue::new(cap(2));
        let pushed: Vec<_> = (0..3).map(|_| ev()).collect();
        assert!(!q.push(pushed[0].clone()));
        assert!(!q.push(pushed[1].clone()));
        assert!(q.push(pushed[2].clone()), "the third push overflows");
        assert_eq!(lag_count(&q.recv().await.unwrap()), Some(1));
        assert!(Arc::ptr_eq(&q.recv().await.unwrap(), &pushed[1]));
        assert!(Arc::ptr_eq(&q.recv().await.unwrap(), &pushed[2]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overflow_drops_telemetry_before_durable_events() {
        let telemetry = || -> Arc<dyn Event> { Arc::new(ObserverLagged { dropped: 0 }) };
        let q = ObserverQueue::new(cap(2));
        let (durable, delta, later) = (ev(), telemetry(), ev());
        q.push(durable.clone());
        q.push(delta);
        assert!(q.push(later.clone()), "the telemetry makes room");
        assert!(q.push(telemetry()), "a new telemetry event is the one dropped");
        assert_eq!(lag_count(&q.recv().await.unwrap()), Some(2));
        assert!(Arc::ptr_eq(&q.recv().await.unwrap(), &durable));
        assert!(Arc::ptr_eq(&q.recv().await.unwrap(), &later));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sustained_overflow_stays_bounded_with_one_marker() {
        let q = ObserverQueue::new(cap(2));
        for _ in 0..100 {
            q.push(ev());
        }
        assert_eq!(q.state.lock().events.len(), 2);
        assert_eq!(lag_count(&q.recv().await.unwrap()), Some(98));
        assert!(lag_count(&q.recv().await.unwrap()).is_none());
        assert!(lag_count(&q.recv().await.unwrap()).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_drains_then_ends() {
        let q = Arc::new(ObserverQueue::new(cap(4)));
        q.push(ev());
        let waiter = tokio::spawn({
            let q = q.clone();
            async move {
                let mut n = 0;
                while q.recv().await.is_some() {
                    n += 1;
                }
                n
            }
        });
        tokio::task::yield_now().await;
        q.push(ev());
        q.close();
        assert_eq!(waiter.await.unwrap(), 2);
    }
}
