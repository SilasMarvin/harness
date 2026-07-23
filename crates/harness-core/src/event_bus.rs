//! Event bus: fan-out to per-observer queues with drop-oldest overflow,
//! journal append, broadcast for late subscribers.
//!
//! Spec §9 (revised Phase 1): per-observer queues cap and drop oldest on
//! overflow. Lag is reported through queue-side state and through the
//! return value of [`ObserverQueue::push`]; no synthetic lag `Custom`
//! events are inserted into the deque. The agent never blocks on an
//! observer; queue overflow is observed, not awaited on.
//!
//! Shutdown closes every [`ObserverQueue`] so consumer tasks parked in
//! [`ObserverQueue::recv`] wake up and exit. Dropping the harness cancels
//! the bus, which performs the same close on its way out.
//!
//! # Sequence numbering (Phase 2.5)
//!
//! Every dispatched event receives a bus-allocated sequence number
//! from [`EventBus::seq`]. The same value is written to
//! `journal::Record::seq`, broadcast inside an [`ObservedEvent`]
//! envelope, and pushed onto observer queues. There is exactly one
//! counter; there is no per-stream or per-receiver sequence.
//!
//! Restart stability is achieved by [`crate::journal::Journal::max_seq`]
//! during `HarnessBuilder::try_build`: the bus atomic is seeded from
//! the journal's high-water mark so the first record appended after a
//! process restart is `max(prior seq) + 1`. A fresh harness with no
//! journal (or a journal whose `max_seq` returns `Ok(None)`) starts
//! at `0`.
//!
//! The bus has a single broadcast channel that delivers bus-allocated
//! [`ObservedEvent`] envelopes. Subscribers see `Arc<ObservedEvent>`
//! and dereference `ObservedEvent::event` to reach the underlying
//! `Arc<dyn Event>` for pattern-matching.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::event::Event;
use crate::event_envelope::ObservedEvent;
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

/// Lag state for a single [`ObserverQueue`]. The bus observes this after
/// each push so the lag signal can be surfaced through bus-level
/// diagnostics without ever inserting a synthetic `Custom` event into the
/// observer's deque.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LagInfo {
    /// Total events dropped because the queue was at capacity when a
    /// new event arrived. Monotonic for the lifetime of the queue.
    pub dropped: u64,
}

pub(crate) struct ObserverEntry {
    pub(crate) queue: Arc<ObserverQueue>,
    pub(crate) task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Bounded FIFO per-observer queue. The bus calls `push`; the
/// observer task calls `recv().await`. The `permits` semaphore
/// counts the number of items waiting and provides race-free
/// wakeup.
///
/// Overflow policy: when `push` is called against a full queue, the
/// oldest event is dropped and the new event is appended. The queue
/// never grows beyond `cap`. Lag is observable through the returned
/// [`LagInfo`] and through [`ObserverQueue::lagged`].
///
/// Closing the queue (via [`ObserverQueue::close`]) closes the
/// semaphore so any [`ObserverQueue::recv`] parked in
/// `permits.acquire()` returns `None`. The bus calls `close` on every
/// observer queue after the shutdown cancellation token fires so the
/// consumer tasks unblock.
pub(crate) struct ObserverQueue {
    inner: parking_lot::Mutex<VecDeque<Arc<dyn Event>>>,
    permits: tokio::sync::Semaphore,
    cap: usize,
    lag: parking_lot::Mutex<LagInfo>,
}

impl ObserverQueue {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            inner: parking_lot::Mutex::new(VecDeque::with_capacity(cap)),
            permits: tokio::sync::Semaphore::new(0),
            cap,
            lag: parking_lot::Mutex::new(LagInfo::default()),
        }
    }

    /// Push an event. If the queue is at capacity, the oldest event is
    /// dropped, the queue's cumulative `LagInfo::dropped` counter is
    /// incremented, and the new event is appended. The deque length never
    /// exceeds `cap`.
    ///
    /// Returns a [`LagInfo`] describing the events dropped by this call
    /// only (`dropped == 0` when the queue had room). For the cumulative
    /// count use [`ObserverQueue::lagged`].
    pub(crate) fn push(&self, ev: Arc<dyn Event>) -> LagInfo {
        let mut q = self.inner.lock();
        let mut lag = self.lag.lock();
        let dropped_now: u64 = if q.len() >= self.cap {
            q.pop_front();
            lag.dropped += 1;
            1
        } else {
            0
        };
        q.push_back(ev);
        drop(lag);
        drop(q);
        // Release the permit after the event is visible to consumers so a
        // racing `recv()` cannot pop an empty deque.
        self.permits.add_permits(1);
        LagInfo { dropped: dropped_now }
    }

    /// Cumulative lag state for this queue. The bus can read this after
    /// each `push` to surface lag through bus-level diagnostics.
    #[allow(dead_code)]
    pub(crate) fn lagged(&self) -> LagInfo {
        *self.lag.lock()
    }

    /// Current length of the inner deque. For tests/diagnostics.
    #[allow(dead_code)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// True when the inner deque is empty.
    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        self.inner.lock().is_empty()
    }

    /// Close the queue. Any [`recv`](Self::recv) calls parked in
    /// `permits.acquire()` wake up and return `None`. The bus calls
    /// this on every observer queue after shutdown.
    pub(crate) fn close(&self) {
        self.permits.close();
    }

    /// Await the next event. Returns `None` when the queue is closed
    /// (via [`Self::close`]) or when all permits have been drained and
    /// the semaphore is closed.
    pub(crate) async fn recv(&self) -> Option<Arc<dyn Event>> {
        let permit = self.permits.acquire().await.ok()?;
        permit.forget();
        self.inner.lock().pop_front()
    }
}

pub struct EventBus {
    pub(crate) observers: Vec<Arc<ObserverQueue>>,
    pub(crate) journal: Option<Arc<dyn Journal>>,
    /// Single bus broadcast: delivers bus-allocated [`ObservedEvent`]
    /// envelopes to every subscriber. Subscribers reach the underlying
    /// event payload via `ObservedEvent::event`. Observer queues
    /// continue to receive raw `Arc<dyn Event>` directly because the
    /// observer machinery predates the envelope channel.
    pub(crate) envelope_broadcast: tokio::sync::broadcast::Sender<Arc<ObservedEvent>>,
    /// Single writer of every `Record::seq` and
    /// `ObservedEvent::sequence`. Seeded at `HarnessBuilder::try_build`
    /// from `Journal::max_seq` for restart-stable rehydration, or
    /// from `0` for a fresh journal.
    pub(crate) seq: Arc<AtomicUsize>,
    /// Fired by `Harness::shutdown_observers` (and by the cancel
    /// propagation through `cancel_root`). When observed, the
    /// dispatch task drains the events channel and exits — this is
    /// the fast-exit path that lets `shutdown_observers` complete
    /// within its deadline. The drain is bounded by
    /// `DRAIN_TIMEOUT` so a stuck channel can't hang the dispatch
    /// forever.
    pub(crate) shutdown: CancellationToken,
}

/// Maximum time the dispatch task spends draining the events channel
/// after observing shutdown. The drain normally completes when the
/// channel closes naturally (cancel propagates, join tasks finish,
/// senders drop), which happens in milliseconds. The bound is a
/// defense against the pathological case where a sender outlives
/// shutdown.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(20);

impl EventBus {
    pub(crate) async fn run(self, mut rx: mpsc::UnboundedReceiver<Arc<dyn Event>>) {
        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    // Drain any remaining events before exiting. The
                    // drain ends when the channel closes (all senders
                    // dropped) or when DRAIN_TIMEOUT elapses, whichever
                    // comes first. In the normal case, the channel
                    // closes within milliseconds of cancel propagation.
                    let drain = async {
                        while let Some(ev) = rx.recv().await {
                            self.process(&ev).await;
                        }
                    };
                    let _ = tokio::time::timeout(DRAIN_TIMEOUT, drain).await;
                    break;
                }
                ev = rx.recv() => {
                    let Some(ev) = ev else { break };
                    self.process(&ev).await;
                }
            }
        }
        // After shutdown, close every observer queue so any consumer
        // task parked in `permits.acquire()` wakes up and exits its
        // recv loop.
        for q in &self.observers {
            q.close();
        }
    }

    async fn process(&self, ev: &Arc<dyn Event>) {
        let agent = ev.agent();
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) as u64;
        let observed = Arc::new(ObservedEvent { sequence: seq, event: ev.clone() });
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
        // Single bus broadcast: every subscriber sees
        // every dispatched event in dispatch order.
        let _ = self.envelope_broadcast.send(observed);
        for q in &self.observers {
            q.push(ev.clone());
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
    use std::time::Duration;

    use super::*;
    use crate::Error;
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
        assert_eq!(q.len(), 3);
        assert_eq!(q.lagged(), LagInfo { dropped: 0 });
        for _ in 0..3 {
            assert!(q.recv().await.unwrap().agent().as_u64() > 0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bounded_under_repeated_overflow() {
        let cap = 4;
        let q = ObserverQueue::new(cap);
        // Push 10x the capacity without any consumer running. The
        // inner deque must stay bounded at `cap`, the cumulative lag
        // counter must record every drop, and `push` must report the
        // per-call drop count.
        for i in 0..(cap * 10) {
            let info = q.push(ev());
            if i < cap {
                assert_eq!(info.dropped, 0, "no drops before filling cap (i={i})");
            } else {
                assert_eq!(info.dropped, 1, "exactly one drop per overflow (i={i})");
            }
            assert!(q.len() <= cap, "queue length {} exceeded cap {} at i={i}", q.len(), cap);
        }
        assert_eq!(q.len(), cap);
        let expected_drops = (cap * 10 - cap) as u64;
        assert_eq!(
            q.lagged(),
            LagInfo { dropped: expected_drops },
            "cumulative lag must report every dropped event",
        );
        // No synthetic `Custom` markers are inserted: drain the queue
        // and verify each popped event is a real `AgentFinished`, not a
        // lag marker.
        let mut real = 0usize;
        for _ in 0..cap {
            let popped = q.recv().await.expect("queue must still serve items");
            assert!(
                popped.as_any().downcast_ref::<AgentFinished>().is_some(),
                "deque must contain only real events; no synthetic lag marker",
            );
            real += 1;
        }
        assert_eq!(real, cap);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_wakes_parked_recv_with_none() {
        let q: Arc<ObserverQueue> = Arc::new(ObserverQueue::new(4));
        let q2 = q.clone();
        let handle = tokio::spawn(async move { q2.recv().await });
        // Give the recv task a chance to park on permits.acquire().
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        q.close();
        let result = tokio::time::timeout(Duration::from_millis(100), handle)
            .await
            .expect("recv task did not return within 100ms after close")
            .expect("recv task panicked");
        assert!(result.is_none(), "recv must return None after close");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_after_push_drains_remaining_events() {
        // Closing a non-empty queue must still let consumers drain the
        // remaining events before recv() returns None.
        let q: Arc<ObserverQueue> = Arc::new(ObserverQueue::new(4));
        q.push(ev());
        q.push(ev());
        assert_eq!(q.len(), 2);
        // Spawn the consumer task BEFORE closing so its recv() calls are
        // racing against close(). The two events must drain before the
        // closed-semaphore wakeup surfaces.
        let q1 = q.clone();
        let consumer = tokio::spawn(async move {
            let mut out = Vec::new();
            for _ in 0..2 {
                match tokio::time::timeout(Duration::from_millis(100), q1.recv()).await {
                    Ok(Some(ev)) => out.push(ev),
                    Ok(None) => break,
                    Err(_) => panic!("drain recv timed out"),
                }
            }
            // Third recv should be None because the queue was closed.
            let next = tokio::time::timeout(Duration::from_millis(100), q1.recv())
                .await
                .expect("final recv timed out");
            assert!(next.is_none(), "final recv must be None after close");
            out
        });
        // Give the consumer a chance to register interest on the semaphore.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        q.close();
        let out = consumer.await.expect("consumer task panicked");
        assert_eq!(out.len(), 2);
        for ev in out {
            assert!(ev.agent().as_u64() > 0);
        }
    }

    // -----------------------------------------------------------------
    // Phase 2.5: envelope broadcast and sequence rehydration tests.
    // -----------------------------------------------------------------

    /// A `Journal` impl whose `max_seq` is fixed; used to verify the
    /// bus's atomic is seeded from the persisted high-water mark on
    /// `HarnessBuilder::try_build`.
    struct FixedMaxSeqJournal {
        max_seq: Option<u64>,
    }

    #[async_trait::async_trait]
    impl Journal for FixedMaxSeqJournal {
        async fn append(&self, _record: &crate::journal::Record) -> Result<(), Error> {
            Ok(())
        }
        fn load(
            &self,
            _agent: AgentId,
        ) -> futures::stream::BoxStream<'static, Result<crate::journal::Record, Error>> {
            Box::pin(futures::stream::empty())
        }
        fn max_seq(&self) -> Result<Option<u64>, Error> {
            Ok(self.max_seq)
        }
    }

    /// A `Journal` that intentionally does NOT override `max_seq`,
    /// exercising the default impl that returns `Ok(None)`.
    struct UnrehydratableJournal;

    #[async_trait::async_trait]
    impl Journal for UnrehydratableJournal {
        async fn append(&self, _record: &crate::journal::Record) -> Result<(), Error> {
            Ok(())
        }
        fn load(
            &self,
            _agent: AgentId,
        ) -> futures::stream::BoxStream<'static, Result<crate::journal::Record, Error>> {
            Box::pin(futures::stream::empty())
        }
        // Inherits the default `max_seq` -> `Ok(None)`.
    }

    /// A `Journal` whose `max_seq` returns an `Err` to verify
    /// `try_build` propagates the error rather than silently falling
    /// back to `0`.
    struct FailingMaxSeqJournal;

    #[async_trait::async_trait]
    impl Journal for FailingMaxSeqJournal {
        async fn append(&self, _record: &crate::journal::Record) -> Result<(), Error> {
            Ok(())
        }
        fn load(
            &self,
            _agent: AgentId,
        ) -> futures::stream::BoxStream<'static, Result<crate::journal::Record, Error>> {
            Box::pin(futures::stream::empty())
        }
        fn max_seq(&self) -> Result<Option<u64>, Error> {
            Err(Error::Journal("max_seq read failed".into()))
        }
    }

    #[test]
    fn journal_max_seq_default_impl_returns_none() {
        // The default `Journal::max_seq` impl returns `Ok(None)`. An
        // impl that does not override it inherits this behavior.
        let j = UnrehydratableJournal;
        assert_eq!(j.max_seq().unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn event_bus_seq_starts_at_zero_for_empty_journal() {
        // A fresh harness with a journal whose `max_seq` returns
        // `Ok(None)` starts the bus atomic at `0`, so the first
        // dispatched event's `ObservedEvent::sequence` is `0`.
        let journal = Arc::new(UnrehydratableJournal);
        let harness = crate::runtime::Harness::builder()
            .journal(journal)
            .try_build()
            .expect("try_build must succeed when max_seq returns Ok(None)");

        // Dispatch a single event through the bus.
        let _ = harness.shared.events.send(ev());

        let mut rx = harness.subscribe();
        let observed = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("envelope recv timed out")
            .expect("envelope channel closed unexpectedly");
        assert_eq!(
            observed.sequence, 0,
            "first event seq must be 0 when journal has no prior records",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn event_bus_seq_rehydrates_from_persisted_max_seq() {
        // A journal whose `max_seq` returns `Some(N)` seeds the bus
        // atomic to `N + 1`, so the first event dispatched after
        // rehydration has `ObservedEvent::sequence == N + 1`.
        let journal = Arc::new(FixedMaxSeqJournal { max_seq: Some(42) });
        let harness = crate::runtime::Harness::builder()
            .journal(journal)
            .try_build()
            .expect("try_build must succeed when max_seq returns Ok(Some(_))");

        // Dispatch a single event through the bus.
        let _ = harness.shared.events.send(ev());

        let mut rx = harness.subscribe();
        let observed = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("envelope recv timed out")
            .expect("envelope channel closed unexpectedly");
        assert_eq!(
            observed.sequence, 43,
            "first event seq must be max(prior seq) + 1 = 42 + 1 = 43",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn event_bus_seq_rehydration_propagates_read_error() {
        // A journal whose `max_seq` returns `Err` causes `try_build`
        // to return that error; the harness is not constructed, so
        // there is no bus atomic to silently fall back to `0`.
        let journal = Arc::new(FailingMaxSeqJournal);
        let result = crate::runtime::Harness::builder().journal(journal).try_build();
        match result {
            Err(Error::Journal(msg)) => {
                assert!(
                    msg.contains("max_seq read failed"),
                    "expected the journal's max_seq error to propagate; got {msg:?}",
                );
            }
            Err(other) => panic!("expected Err(Journal(_)), got {other:?}"),
            Ok(_) => panic!("expected Err(Journal(_)) on journal read failure, got Ok"),
        }
    }
}
