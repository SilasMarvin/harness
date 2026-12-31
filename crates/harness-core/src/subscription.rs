//! [`Event`], and the event bus: it fans every event out to the queue of each live [`Events`]
//! subscription. It never journals; the runtime journals durable events before emitting them.
//!
//! Subscription queues are bounded. On overflow a queue drops its oldest telemetry event, or its
//! oldest event when it holds only durable ones. The subscriber then receives a [`Lagged`]
//! counting the dropped events before the events that survived. Agents never block on a
//! subscriber.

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
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as _;
use serde_json::Map;
use serde_json::Value;

use crate::after::After;
use crate::content::take_field;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::AgentInterrupted;
use crate::event::AgentSpawned;
use crate::event::ContextCheckpoint;
use crate::event::Custom;
use crate::event::DeliveryDropped;
use crate::event::Lagged;
use crate::event::MessageAppended;
use crate::event::ModelAttemptDiscarded;
use crate::event::ModelAttemptFailed;
use crate::event::ModelAttemptStarted;
use crate::event::ModelCallCompleted;
use crate::event::ModelCallFailed;
use crate::event::ModelCallStarted;
use crate::event::TextDelta;
use crate::event::ThinkingDelta;
use crate::event::ToolCallCompleted;
use crate::event::ToolCallParked;
use crate::event::ToolCallStarted;
use crate::event::ToolCallUnparked;
use crate::event::ToolInputDelta;
use crate::event::UnknownEvent;
use crate::event::missing_features;
use crate::foreign::contained;
use crate::foreign::discard;
use crate::id::AgentId;

macro_rules! events {
    ($($variant:ident = $tag:literal,)*) => {
        /// Something that happened in the runtime, serialized as a JSON object of its payload's
        /// fields and its [`tag`](Self::tag) under `event`. A [durable](Self::is_durable) event is
        /// journaled before the agent proceeds; every other event is telemetry, sent to
        /// subscribers best-effort and never journaled. An extension's events travel as
        /// [`Custom`](crate::event::Custom).
        #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
        #[serde(tag = "event")]
        #[non_exhaustive]
        pub enum Event {
            $(
                #[doc = concat!("A [`", stringify!($variant), "`] event.")]
                #[serde(rename = $tag)]
                $variant($variant),
            )*
            /// An event this build cannot read, as [`UnknownEvent`] says.
            #[serde(untagged)]
            Unknown(UnknownEvent),
        }

        impl Event {
            /// The event's serialized tag, such as `"message_appended"`.
            pub fn tag(&self) -> &str {
                match self {
                    $(Event::$variant(_) => $tag,)*
                    Event::Unknown(event) => event.tag(),
                }
            }

            /// The event tagged `tag` with fields `data`, [`Event::Unknown`] for an unknown tag or
            /// a feature this build lacks.
            fn from_tagged(tag: String, data: Map<String, Value>) -> Result<Self, String> {
                if !missing_features(&data).map_err(|e| format!("event `{tag}`: {e}"))?.is_empty() {
                    return UnknownEvent::new(tag, data).map(Event::Unknown);
                }
                let known = match tag.as_str() {
                    $($tag => $variant::deserialize(Value::Object(data)).map(Event::$variant),)*
                    _ => return UnknownEvent::new(tag, data).map(Event::Unknown),
                };
                known.map_err(|e| format!("event `{tag}`: {e}"))
            }
        }

        $(
            impl From<$variant> for Event {
                fn from(event: $variant) -> Self {
                    Event::$variant(event)
                }
            }
        )*
    };
}

events! {
    AgentSpawned = "agent_spawned",
    ContextCheckpoint = "context_checkpoint",
    AgentFinished = "agent_finished",
    ModelCallStarted = "model_call_started",
    ModelAttemptStarted = "model_attempt_started",
    ModelAttemptFailed = "model_attempt_failed",
    ThinkingDelta = "thinking_delta",
    TextDelta = "text_delta",
    ToolInputDelta = "tool_input_delta",
    MessageAppended = "message_appended",
    AgentInterrupted = "interrupted",
    ToolCallParked = "tool_call_parked",
    ToolCallUnparked = "tool_call_unparked",
    ToolCallStarted = "tool_call_started",
    ToolCallCompleted = "tool_call_completed",
    ModelCallCompleted = "model_call_completed",
    ModelAttemptDiscarded = "model_attempt_discarded",
    ModelCallFailed = "model_call_failed",
    DeliveryDropped = "delivery_dropped",
    Lagged = "lagged",
    Custom = "custom",
}

impl Event {
    /// The agent the event belongs to; `None` for an event about the runtime as a whole, such as
    /// [`Lagged`](crate::event::Lagged).
    pub fn agent(&self) -> Option<AgentId> {
        match self {
            Event::AgentSpawned(AgentSpawned { agent, .. })
            | Event::ContextCheckpoint(ContextCheckpoint { agent, .. })
            | Event::AgentFinished(AgentFinished { agent, .. })
            | Event::ModelCallStarted(ModelCallStarted { agent, .. })
            | Event::ModelAttemptStarted(ModelAttemptStarted { agent, .. })
            | Event::ModelAttemptFailed(ModelAttemptFailed { agent, .. })
            | Event::ThinkingDelta(ThinkingDelta { agent, .. })
            | Event::TextDelta(TextDelta { agent, .. })
            | Event::ToolInputDelta(ToolInputDelta { agent, .. })
            | Event::MessageAppended(MessageAppended { agent, .. })
            | Event::AgentInterrupted(AgentInterrupted { agent, .. })
            | Event::ToolCallParked(ToolCallParked { agent, .. })
            | Event::ToolCallUnparked(ToolCallUnparked { agent, .. })
            | Event::ToolCallStarted(ToolCallStarted { agent, .. })
            | Event::ToolCallCompleted(ToolCallCompleted { agent, .. })
            | Event::ModelCallCompleted(ModelCallCompleted { agent, .. })
            | Event::ModelAttemptDiscarded(ModelAttemptDiscarded { agent, .. })
            | Event::ModelCallFailed(ModelCallFailed { agent, .. })
            | Event::DeliveryDropped(DeliveryDropped { agent, .. })
            | Event::Custom(Custom { agent, .. }) => Some(*agent),
            Event::Lagged(_) => None,
            Event::Unknown(event) => event.agent,
        }
    }

    /// Whether the runtime journals this event. The durable events are [`AgentSpawned`],
    /// [`ContextCheckpoint`], [`MessageAppended`], [`AgentInterrupted`], [`ToolCallParked`],
    /// [`ToolCallUnparked`], [`ModelCallCompleted`], [`ModelAttemptDiscarded`], [`AgentFinished`],
    /// a [`Custom`] event recorded with [`Cx::record`](crate::Cx::record), and an
    /// [`Unknown`](Event::Unknown) event, which was journaled by another build. Every other
    /// event is telemetry.
    pub fn is_durable(&self) -> bool {
        match self {
            Event::AgentSpawned(_)
            | Event::ContextCheckpoint(_)
            | Event::AgentFinished(_)
            | Event::MessageAppended(_)
            | Event::AgentInterrupted(_)
            | Event::ToolCallParked(_)
            | Event::ToolCallUnparked(_)
            | Event::ModelCallCompleted(_)
            | Event::ModelAttemptDiscarded(_)
            | Event::Unknown(_) => true,
            Event::Custom(custom) => custom.durable,
            Event::ModelCallStarted(_)
            | Event::ModelAttemptStarted(_)
            | Event::ModelAttemptFailed(_)
            | Event::ThinkingDelta(_)
            | Event::TextDelta(_)
            | Event::ToolInputDelta(_)
            | Event::ToolCallStarted(_)
            | Event::ToolCallCompleted(_)
            | Event::ModelCallFailed(_)
            | Event::DeliveryDropped(_)
            | Event::Lagged(_) => false,
        }
    }
}

/// An unknown tag, or a feature this build lacks, reads as [`Event::Unknown`]; any other malformed
/// event is an error.
impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let mut data = match Value::deserialize(de)? {
            Value::Object(data) => data,
            other => {
                return Err(D::Error::custom(format!(
                    "an event must be a JSON object, got: {other}"
                )));
            }
        };
        let tag = match take_field(&mut data, "event") {
            Some(Value::String(tag)) => tag,
            Some(other) => {
                return Err(D::Error::custom(format!("event tag must be a string, got: {other}")));
            }
            None => return Err(D::Error::custom("event has no `event` tag")),
        };
        Event::from_tagged(tag, data).map_err(D::Error::custom)
    }
}

/// Every event emitted after [`Harness::subscribe`](crate::Harness::subscribe) created it, in
/// each agent's order, ending once [`Harness::shutdown`](crate::Harness::shutdown) has emitted the
/// last event. Read it with [`recv`](Self::recv) or as a [`Stream`].
///
/// A slow subscriber never blocks agents. Its queue holds the capacity it was subscribed with;
/// when it overflows, the subscription misses events, telemetry before durable events and oldest
/// first, and next receives a [`Lagged`] saying how many. Dropping it unsubscribes.
///
/// A [durable](Event::is_durable) event is sent once the journal has committed it, so a read of the
/// journal begun after receiving it includes its record, unless the backend has removed that. The
/// durable events of an agent come in the order of their records. Telemetry is sent at once, so it
/// comes after every durable event the agent had waited for, and may come before one that was
/// still being written, as when a policy drops a [`Cx::record`](crate::Cx::record) unfinished.
///
/// An agent's [`AgentFinished`] is the last event of its run: nothing of the agent is sent after
/// it, whatever still holds its [`Cx`](crate::Cx). A run whose finish could not be journaled has
/// none, as when the journal keeps failing or [another runtime took the
/// agent](Error::HeldElsewhere): [`AgentHandle::join`](crate::AgentHandle::join) tells of its end.
/// The events of a later run of it, once it is resumed, begin with an [`AgentSpawned`]. The one
/// event outside any run is a [`DeliveryDropped`]: all that a resume or
/// [`abandon`](crate::Harness::abandon) which fails, or a dropped
/// [`InboxReservation`](crate::InboxReservation), publishes is one for each delivery that was sent
/// to it.
pub struct Events {
    queue: Arc<Queue>,
}

impl Events {
    /// The next event, waiting for one. Fails with [`Error::Closed`] once the subscription has
    /// ended and every event queued for it has been received, and on every later call.
    /// Cancel-safe: dropping the future loses no event.
    pub async fn recv(&mut self) -> Result<Arc<Event>> {
        self.next().await.ok_or(Error::Closed)
    }

    /// The next queued event, or `None` if none is queued. Fails with [`Error::Closed`] once the
    /// subscription has ended and every event queued for it has been received.
    pub fn try_recv(&mut self) -> Result<Option<Arc<Event>>> {
        let mut state = self.queue.state.lock();
        match state.pop() {
            Some(event) => Ok(Some(event)),
            None if state.closed => Err(Error::Closed),
            None => Ok(None),
        }
    }
}

impl Stream for Events {
    type Item = Arc<Event>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(polled) = self.queue.state.lock().poll(cx) {
            return polled;
        }
        // Cloning and dropping a waker runs its owner's code, so neither is done under the lock.
        let waker = cx.waker().clone();
        let mut state = self.queue.state.lock();
        if let Some(polled) = state.poll(cx) {
            drop(state);
            discard(waker);
            return polled;
        }
        let replaced = state.waker.replace(waker);
        drop(state);
        discard(replaced);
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
    telemetry: VecDeque<(u64, Arc<Event>)>,
    durable: VecDeque<(u64, Arc<Event>)>,
    /// The arrival number of the next event pushed.
    next: u64,
    /// Events dropped since the subscriber last received a lag marker.
    dropped: u64,
    closed: bool,
    /// The subscriber waiting for an event, if any.
    waker: Option<Waker>,
}

impl QueueState {
    /// The answer to a poll with `cx`. `None` if its waker is to be kept first.
    fn poll(&mut self, cx: &Context<'_>) -> Option<Poll<Option<Arc<Event>>>> {
        if let Some(event) = self.pop() {
            return Some(Poll::Ready(Some(event)));
        }
        if self.closed {
            return Some(Poll::Ready(None));
        }
        let kept = self.waker.as_ref().is_some_and(|waker| waker.will_wake(cx.waker()));
        kept.then_some(Poll::Pending)
    }

    /// The lag marker if events were dropped since the last one, else the oldest queued event.
    fn pop(&mut self) -> Option<Arc<Event>> {
        if self.dropped > 0 {
            let dropped = std::mem::take(&mut self.dropped);
            return Some(Arc::new(Event::Lagged(Lagged { dropped })));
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
    dropped: Option<Arc<Event>>,
}

impl Release {
    fn run(self) {
        if let Some(waker) = self.waker {
            let _ = contained(|| waker.wake());
        }
        drop(self.dropped);
    }
}

/// An event was queued. What that leaves to do, for each subscription.
#[must_use]
pub(crate) struct Emitted(Vec<(Arc<Queue>, Release)>);

impl Emitted {
    /// Wake the subscribers. Call it once no lock is held.
    pub(crate) fn wake(self) {
        for (queue, release) in self.0 {
            release.run();
            // Its subscription may be gone, and leave its waker to be dropped here.
            discard(queue);
        }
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
    fn push(&self, ev: Arc<Event>) -> Release {
        let mut state = self.state.lock();
        let arrival = state.next;
        state.next += 1;
        match ev.is_durable() {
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
}

impl EventBus {
    pub(crate) fn new() -> Self {
        Self { subscribers: parking_lot::Mutex::new(Some(Vec::new())) }
    }

    /// Queue `ev` for every live subscription, and leave it to `after` to wake their subscribers.
    pub(crate) fn queue(&self, ev: Arc<Event>, after: &mut After) {
        after.emitted(self.push(ev));
    }

    /// Queue `ev` for every live subscription, forgetting those dropped. Does nothing once closed.
    fn push(&self, ev: Arc<Event>) -> Emitted {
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
        Emitted(pushed)
    }

    /// A subscription to every event emitted from now on, queueing up to `capacity` of them; one
    /// that has already ended if the bus is closed. Forgets those dropped.
    pub(crate) fn subscribe(&self, capacity: NonZeroUsize) -> Events {
        let queue = Arc::new(Queue::new(capacity));
        match self.subscribers.lock().as_mut() {
            Some(subscribers) => {
                subscribers.retain(|queue| queue.strong_count() > 0);
                subscribers.push(Arc::downgrade(&queue));
            }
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
            discard(queue);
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

    fn ev() -> Arc<Event> {
        Arc::new(Event::from(AgentFinished {
            agent: AgentId::new(),
            message: None,
            error: None,
            error_kind: None,
            cancel_cause: None,
        }))
    }

    fn lag_count(ev: &Arc<Event>) -> Option<u64> {
        let Event::Lagged(lagged) = &**ev else { return None };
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
    fn push(q: &Queue, ev: Arc<Event>) -> bool {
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
        let telemetry = || Arc::new(Event::from(Lagged { dropped: 0 }));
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
        let telemetry = || Arc::new(Event::from(Lagged { dropped: 0 }));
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
        assert!(events.try_recv().unwrap().is_none());
        let first = ev();
        push(&q, first.clone());
        assert!(Arc::ptr_eq(&events.try_recv().unwrap().unwrap(), &first));
        assert!(events.try_recv().unwrap().is_none());
        push(&q, ev());
        q.close().run();
        let queued = events.try_recv().unwrap();
        assert!(queued.is_some(), "an ended subscription still yields what was queued");
        assert!(matches!(events.try_recv(), Err(Error::Closed)));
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
            while events.recv().await.is_ok() {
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
        let bus = EventBus::new();
        bus.push(ev()).wake();
        let mut events = bus.subscribe(cap(4));
        let later = ev();
        bus.push(later.clone()).wake();
        bus.close();
        bus.push(ev()).wake();
        assert!(Arc::ptr_eq(&events.recv().await.unwrap(), &later));
        assert!(matches!(events.recv().await, Err(Error::Closed)));
        assert!(
            matches!(events.recv().await, Err(Error::Closed)),
            "an ended subscription stays ended"
        );
        let after = bus.subscribe(cap(4)).recv().await;
        assert!(matches!(after, Err(Error::Closed)), "a subscription after close has ended");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_subscription_is_forgotten() {
        let bus = EventBus::new();
        let kept = bus.subscribe(cap(4));
        drop(bus.subscribe(cap(4)));
        bus.push(ev()).wake();
        assert_eq!(bus.subscribers.lock().as_ref().unwrap().len(), 1);
        drop(kept);
    }
}
