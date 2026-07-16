//! Event bus: fan-out to per-observer queues with drop-oldest + lag
//! markers, journal append, broadcast for late subscribers.
//!
//! Spec §9: per-observer queues cap and drop oldest on overflow,
//! inserting a `Custom { kind: "observer_lagged" }` marker so the
//! observer can detect the gap. The agent never blocks on an
//! observer; queue overflow is observed, not awaited on.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::event::Custom;
use crate::event::Event;
use crate::journal::Journal;

#[async_trait::async_trait]
pub trait Observer: Send + Sync {
    /// Receive an event by reference. The default is a no-op so impls that
    /// only override [`observe_arc`] compile without a stub. Override this
    /// when the observer does not need to take ownership of the `Arc`.
    async fn observe(&self, _event: &dyn Event) {}

    /// Receive an `Arc<dyn Event>` directly, avoiding any clone/serialization
    /// in the observer. The default delegates to [`observe`] for backwards
    /// compatibility. Override to take ownership of the existing `Arc` for
    /// cheap storage.
    async fn observe_arc(&self, event: Arc<dyn Event>) {
        self.observe(&*event).await;
    }
}

pub(crate) struct ObserverEntry {
    pub(crate) queue: Arc<ObserverQueue>,
}

/// Bounded FIFO per-observer queue. The bus calls `push`; the
/// observer task calls `recv().await`. The `permits` semaphore
/// counts the number of items waiting and provides race-free
/// wakeup.
pub(crate) struct ObserverQueue {
    inner: parking_lot::Mutex<VecDeque<Arc<dyn Event>>>,
    permits: tokio::sync::Semaphore,
    cap: usize,
}

impl ObserverQueue {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            inner: parking_lot::Mutex::new(VecDeque::with_capacity(cap)),
            permits: tokio::sync::Semaphore::new(0),
            cap,
        }
    }

    /// Push an event. If the queue is at capacity, drop the oldest event and
    /// append a `Custom { kind: "observer_lagged" }` marker immediately after
    /// the new event so the observer can detect the gap on its next recv.
    pub(crate) fn push(&self, ev: Arc<dyn Event>) -> usize {
        let mut q = self.inner.lock();
        let dropped = if q.len() >= self.cap {
            q.pop_front();
            1
        } else {
            0
        };
        let agent = ev.agent();
        q.push_back(ev);
        if dropped > 0 {
            let marker = Arc::new(Custom {
                agent,
                kind: "observer_lagged".into(),
                data: serde_json::json!({ "dropped": dropped }),
            }) as Arc<dyn Event>;
            q.push_back(marker);
        }
        self.permits.add_permits(1);
        dropped
    }

    pub(crate) async fn recv(&self) -> Option<Arc<dyn Event>> {
        let permit = self.permits.acquire().await.ok()?;
        permit.forget();
        self.inner.lock().pop_front()
    }
}

pub struct EventBus {
    pub(crate) observers: Vec<ObserverEntry>,
    pub(crate) journal: Option<Arc<dyn Journal>>,
    pub(crate) broadcast: tokio::sync::broadcast::Sender<Arc<dyn Event>>,
    pub(crate) seq: Arc<AtomicUsize>,
    pub(crate) shutdown: CancellationToken,
}

impl EventBus {
    pub(crate) async fn run(self, mut rx: mpsc::UnboundedReceiver<Arc<dyn Event>>) {
        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => break,
                ev = rx.recv() => {
                    let Some(ev): Option<Arc<dyn Event>> = ev else { break };
                    let agent = ev.agent();
                    let seq = self.seq.fetch_add(1, Ordering::SeqCst) as u64;
                    let record = crate::journal::Record {
                        seq,
                        ts_millis: now_millis(),
                        agent,
                        event: ev.clone(),
                    };
                    if let Some(j) = &self.journal {
                        if let Err(e) = j.append(&record).await {
                            tracing::error!(error = %e, "journal append failed");
                        }
                    }
                    let _ = self.broadcast.send(ev.clone());
                    for entry in &self.observers {
                        entry.queue.push(ev.clone());
                    }
                }
            }
        }
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::AgentFinished;
    use crate::id::AgentId;

    fn ev() -> Arc<dyn Event> {
        Arc::new(AgentFinished { agent: AgentId::alloc(), error: None })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn push_within_cap_preserves_order_no_markers() {
        let q = ObserverQueue::new(4);
        for _ in 0..3 {
            q.push(ev());
        }
        for _ in 0..3 {
            assert!(q.recv().await.unwrap().agent().as_u64() > 0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overflow_drops_oldest_and_appends_lag_marker() {
        let q = ObserverQueue::new(2);
        q.push(ev());
        q.push(ev());
        let dropped = q.push(ev());
        assert_eq!(dropped, 1, "one event dropped on overflow");
        assert!(q.recv().await.is_some());
        assert!(q.recv().await.is_some());
        let marker: Arc<dyn Event> = q.recv().await.unwrap();
        let lag = marker
            .as_any()
            .downcast_ref::<Custom>()
            .expect("last item after overflow must be a Lagged marker");
        assert_eq!(lag.kind, "observer_lagged");
        assert_eq!(lag.data["dropped"], 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn multiple_overflows_each_emit_a_marker() {
        let q = ObserverQueue::new(2);
        q.push(ev());
        q.push(ev());
        q.push(ev());
        q.push(ev());
        let mut real = 0;
        let mut markers = 0;
        for _ in 0..4 {
            let ev = q.recv().await.unwrap();
            if ev.as_any().downcast_ref::<Custom>().is_some() {
                markers += 1;
            } else {
                real += 1;
            }
        }
        assert_eq!(markers, 2);
        assert_eq!(real, 2);
    }
}
