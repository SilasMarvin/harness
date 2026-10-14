//! Event bus: fans every event out to the queue of each live [`Events`] subscription. It never
//! journals; the runtime journals durable events before emitting them.
//!
//! Subscription queues are bounded. On overflow a queue drops its oldest telemetry event, or its
//! oldest event when it holds only durable ones, so a slow subscriber keeps lifecycle and message
//! events for as long as it has telemetry to lose. The subscriber then receives a
//! [`Lagged`] counting the dropped events before the events that survived. Agents never
//! block on a subscriber.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Weak;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use futures::Stream;
use futures::StreamExt;

use crate::event::Event;
use crate::event::Lagged;

/// Every event emitted after [`Harness::subscribe`](crate::Harness::subscribe) created it, in
/// each agent's order, ending once [`Harness::shutdown`](crate::Harness::shutdown) has emitted the
/// last event. Read it with [`recv`](Self::recv) or as a [`Stream`].
///
/// A slow subscriber never blocks agents. Its queue holds
/// [`RuntimeConfig::subscription_capacity`](crate::RuntimeConfig::subscription_capacity) events;
/// when it overflows, the subscription misses events, telemetry before durable events and oldest
/// first, and next receives a [`Lagged`] saying how many. Dropping it unsubscribes.
pub struct Events {
    queue: Arc<Queue>,
}

impl Events {
    /// The next event, or `None` once the subscription has ended and every event queued for it
    /// has been received; `None` again on every later call. Cancel-safe: dropping the future
    /// loses no event.
    pub async fn recv(&mut self) -> Option<Arc<dyn Event>> {
        self.next().await
    }

    /// The next queued event, without waiting; `None` when none is queued, whether or not the
    /// subscription has ended.
    pub fn try_recv(&mut self) -> Option<Arc<dyn Event>> {
        self.queue.state.lock().pop()
    }
}

impl Stream for Events {
    type Item = Arc<dyn Event>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut state = self.queue.state.lock();
        if let Some(ev) = state.pop() {
            return Poll::Ready(Some(ev));
        }
        if state.closed {
            return Poll::Ready(None);
        }
        match &mut state.waker {
            Some(waker) => waker.clone_from(cx.waker()),
            None => state.waker = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Events").finish_non_exhaustive()
    }
}

/// Bounded FIFO queue feeding one subscription.
struct Queue {
    state: parking_lot::Mutex<QueueState>,
    cap: usize,
}

/// Telemetry and durable events wait in separate queues, so an overflow finds the oldest telemetry
/// at once. Each event carries its arrival number, which restores the order they were pushed in.
struct QueueState {
    telemetry: VecDeque<(u64, Arc<dyn Event>)>,
    durable: VecDeque<(u64, Arc<dyn Event>)>,
    /// The arrival number of the next event pushed.
    next: u64,
    /// Events dropped since the subscriber last received a lag marker.
    dropped: u64,
    closed: bool,
    /// The subscriber waiting for an event, if any.
    waker: Option<Waker>,
}

impl QueueState {
    /// The lag marker if events were dropped since the last one, else the oldest queued event.
    fn pop(&mut self) -> Option<Arc<dyn Event>> {
        if self.dropped > 0 {
            let dropped = std::mem::take(&mut self.dropped);
            return Some(Arc::new(Lagged { dropped }));
        }
        let oldest = match (self.telemetry.front(), self.durable.front()) {
            (Some((t, _)), Some((d, _))) if d < t => &mut self.durable,
            (Some(_), _) => &mut self.telemetry,
            (None, _) => &mut self.durable,
        };
        oldest.pop_front().map(|(_, ev)| ev)
    }

    fn len(&self) -> usize {
        self.telemetry.len() + self.durable.len()
    }
}

/// What a push or close leaves to do once no lock is held: wake the subscriber, and drop the
/// event discarded to make room.
#[must_use]
struct Release {
    waker: Option<Waker>,
    dropped: Option<Arc<dyn Event>>,
}

impl Release {
    fn run(self) {
        if let Some(waker) = self.waker {
            waker.wake();
        }
        drop(self.dropped);
    }
}

impl Queue {
    fn new(cap: NonZeroUsize) -> Self {
        Self {
            state: parking_lot::Mutex::new(QueueState {
                telemetry: VecDeque::new(),
                durable: VecDeque::new(),
                next: 0,
                dropped: 0,
                closed: false,
                waker: None,
            }),
            cap: cap.get(),
        }
    }

    /// Queue `ev`, dropping an event, possibly `ev` itself, if the queue overflows.
    fn push(&self, ev: Arc<dyn Event>) -> Release {
        let mut state = self.state.lock();
        let arrival = state.next;
        state.next += 1;
        match ev.durable() {
            true => state.durable.push_back((arrival, ev)),
            false => state.telemetry.push_back((arrival, ev)),
        }
        let dropped = (state.len() > self.cap).then(|| {
            state.dropped += 1;
            let (_, victim) = match state.telemetry.pop_front() {
                Some(victim) => victim,
                None => state.durable.pop_front().expect("an overflowing queue holds events"),
            };
            victim
        });
        Release { waker: state.waker.take(), dropped }
    }

    /// Stops accepting events; the subscriber still receives the ones already queued.
    fn close(&self) -> Release {
        let mut state = self.state.lock();
        state.closed = true;
        Release { waker: state.waker.take(), dropped: None }
    }
}

/// Emitters push straight into every subscription's queue under one lock, so all subscriptions
/// see events in the same order, and each sees exactly the events emitted after it registered.
pub(crate) struct EventBus {
    /// `None` once closed.
    subscribers: parking_lot::Mutex<Option<Vec<Weak<Queue>>>>,
    capacity: NonZeroUsize,
}

impl EventBus {
    pub(crate) fn new(capacity: NonZeroUsize) -> Self {
        Self { subscribers: parking_lot::Mutex::new(Some(Vec::new())), capacity }
    }

    /// Queue `ev` for every live subscription, forgetting dropped ones. Does nothing once closed.
    /// Subscribers are woken, and the queues and events released, after the lock is.
    pub(crate) fn emit(&self, ev: Arc<dyn Event>) {
        let mut pushed = Vec::new();
        if let Some(subscribers) = self.subscribers.lock().as_mut() {
            subscribers.retain(|queue| match queue.upgrade() {
                Some(queue) => {
                    let release = queue.push(ev.clone());
                    pushed.push((queue, release));
                    true
                }
                None => false,
            });
        }
        for (_queue, release) in pushed {
            release.run();
        }
    }

    /// A subscription to every event emitted from now on; one that has already ended if the bus
    /// is closed.
    pub(crate) fn subscribe(&self) -> Events {
        let queue = Arc::new(Queue::new(self.capacity));
        match self.subscribers.lock().as_mut() {
            Some(subscribers) => subscribers.push(Arc::downgrade(&queue)),
            None => queue.close().run(),
        }
        Events { queue }
    }

    /// Emit nothing more. Each subscription ends once it has received what is already queued.
    /// Idempotent.
    pub(crate) fn close(&self) {
        let Some(subscribers) = self.subscribers.lock().take() else { return };
        for queue in subscribers.iter().filter_map(Weak::upgrade) {
            queue.close().run();
        }
    }
}

impl Drop for EventBus {
    fn drop(&mut self) {
        self.close();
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
        let lagged = ev.as_any().downcast_ref::<Lagged>()?;
        assert_eq!(ev.agent(), None);
        Some(lagged.dropped)
    }

    fn cap(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    /// A queue of capacity `n` and the subscription reading it.
    fn queue(n: usize) -> (Arc<Queue>, Events) {
        let queue = Arc::new(Queue::new(cap(n)));
        (queue.clone(), Events { queue })
    }

    /// Push `ev`; returns whether an event was dropped to make room.
    fn push(q: &Queue, ev: Arc<dyn Event>) -> bool {
        let release = q.push(ev);
        let overflowed = release.dropped.is_some();
        release.run();
        overflowed
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn push_within_cap_preserves_order_no_markers() {
        let (q, mut events) = queue(4);
        let pushed: Vec<_> = (0..3).map(|_| ev()).collect();
        for e in &pushed {
            assert!(!push(&q, e.clone()));
        }
        for e in &pushed {
            assert!(Arc::ptr_eq(&events.recv().await.unwrap(), e));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overflow_drops_oldest_and_reports_the_gap_first() {
        let (q, mut events) = queue(2);
        let pushed: Vec<_> = (0..3).map(|_| ev()).collect();
        assert!(!push(&q, pushed[0].clone()));
        assert!(!push(&q, pushed[1].clone()));
        assert!(push(&q, pushed[2].clone()), "the third push overflows");
        assert_eq!(lag_count(&events.recv().await.unwrap()), Some(1));
        assert!(Arc::ptr_eq(&events.recv().await.unwrap(), &pushed[1]));
        assert!(Arc::ptr_eq(&events.recv().await.unwrap(), &pushed[2]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overflow_drops_telemetry_before_durable_events() {
        let telemetry = || -> Arc<dyn Event> { Arc::new(Lagged { dropped: 0 }) };
        let (q, mut events) = queue(2);
        let (durable, delta, later) = (ev(), telemetry(), ev());
        push(&q, durable.clone());
        push(&q, delta);
        assert!(push(&q, later.clone()), "the telemetry makes room");
        assert!(push(&q, telemetry()), "a new telemetry event is the one dropped");
        assert_eq!(lag_count(&events.recv().await.unwrap()), Some(2));
        assert!(Arc::ptr_eq(&events.recv().await.unwrap(), &durable));
        assert!(Arc::ptr_eq(&events.recv().await.unwrap(), &later));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mixed_events_arrive_in_push_order_and_overflow_drops_the_oldest_telemetry() {
        let telemetry = || -> Arc<dyn Event> { Arc::new(Lagged { dropped: 0 }) };
        let (q, mut events) = queue(4);
        let pushed = [telemetry(), ev(), telemetry(), ev()];
        for e in &pushed {
            push(&q, e.clone());
        }
        let late = ev();
        assert!(push(&q, late.clone()));
        assert_eq!(lag_count(&events.recv().await.unwrap()), Some(1));
        for e in [&pushed[1], &pushed[2], &pushed[3], &late] {
            assert!(Arc::ptr_eq(&events.recv().await.unwrap(), e), "in push order");
        }
        let (q, mut events) = queue(2);
        let (first, second) = (ev(), ev());
        push(&q, first);
        push(&q, second.clone());
        assert!(push(&q, ev()), "an all-durable queue drops its oldest");
        assert_eq!(lag_count(&events.recv().await.unwrap()), Some(1));
        assert!(Arc::ptr_eq(&events.recv().await.unwrap(), &second));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn try_recv_takes_what_is_queued_without_waiting() {
        let (q, mut events) = queue(4);
        assert!(events.try_recv().is_none());
        let first = ev();
        push(&q, first.clone());
        assert!(Arc::ptr_eq(&events.try_recv().unwrap(), &first));
        assert!(events.try_recv().is_none());
        push(&q, ev());
        q.close().run();
        assert!(events.try_recv().is_some(), "an ended subscription still yields what was queued");
        assert!(events.try_recv().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sustained_overflow_stays_bounded_with_one_marker() {
        let (q, mut events) = queue(2);
        for _ in 0..100 {
            push(&q, ev());
        }
        assert_eq!(q.state.lock().len(), 2);
        assert_eq!(lag_count(&events.recv().await.unwrap()), Some(98));
        assert!(lag_count(&events.recv().await.unwrap()).is_none());
        assert!(lag_count(&events.recv().await.unwrap()).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_drains_then_ends() {
        let (q, mut events) = queue(4);
        push(&q, ev());
        let waiter = tokio::spawn(async move {
            let mut n = 0;
            while events.recv().await.is_some() {
                n += 1;
            }
            n
        });
        tokio::task::yield_now().await;
        push(&q, ev());
        q.close().run();
        assert_eq!(waiter.await.unwrap(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_subscription_sees_only_later_events_and_ends_after_close() {
        let bus = EventBus::new(cap(4));
        bus.emit(ev());
        let mut events = bus.subscribe();
        let later = ev();
        bus.emit(later.clone());
        bus.close();
        bus.emit(ev());
        assert!(Arc::ptr_eq(&events.recv().await.unwrap(), &later));
        assert!(events.recv().await.is_none());
        assert!(events.recv().await.is_none(), "an ended subscription stays ended");
        assert!(bus.subscribe().recv().await.is_none(), "a subscription after close has ended");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_subscription_is_forgotten() {
        let bus = EventBus::new(cap(4));
        let kept = bus.subscribe();
        drop(bus.subscribe());
        bus.emit(ev());
        assert_eq!(bus.subscribers.lock().as_ref().unwrap().len(), 1);
        drop(kept);
    }
}
