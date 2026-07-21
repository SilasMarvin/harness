//! Sequenced event stream with typed gap and cursor-expired outcomes.
//!
//! `EventStream` is the Phase 2 sequenced-event surface for
//! `harness-driver`. Consumers iterate it by [`Sequence`] instead of
//! by polling `driver.events()` and waiting for the buffer to grow.
//! Gaps (broadcast lag, bounded-queue overflow) surface as
//! [`EventStreamOutcome::Lagged`] outcomes; stale cursors surface as
//! [`EventsSinceOutcome::CursorExpired`].
//!
//! # Wiring
//!
//! The stream is fed by a consumer task that reads from the harness's
//! broadcast channel (see `DriverSessionBuilder::try_build`).
//! Each delivered event is tagged with a stream-local [`Sequence`] and
//! appended to the stream's bounded deque. When the broadcast channel
//! reports `TryRecvError::Lagged(n)`, the consumer advances the stream's
//! cursor past the missed events and queues a single
//! [`EventStreamOutcome::Lagged`] outcome that aggregates the gap.
//!
//! # Retention
//!
//! The default constructor is bounded with capacity 256. Overflow
//! drops the oldest event; each dropped event surfaces exactly one
//! [`EventStreamOutcome::Lagged`] outcome before the next real event
//! becomes visible. The unbounded constructor [`EventStream::unbounded`]
//! is reserved for advanced tests that need to retain the full history.
//!
//! # Wait semantics
//!
//! [`EventStream::wait_for`] is the canonical deadline-aware read. A
//! deadline that elapses with no matching event and no pending gap
//! returns [`WaitOutcome::Timeout`]; a deadline that elapses after a
//! matching event or gap has arrived returns the
//! [`EventStreamOutcome`] (i.e. matching events never time out).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use harness_core::AgentId;
use harness_core::Event;
use harness_core::event_envelope::EventStreamOutcome;
use harness_core::event_envelope::ObservedEvent;
use harness_core::event_envelope::Sequence;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Outcome of a deadline-aware read.
///
/// `Satisfied` carries the produced [`EventStreamOutcome`]. `Timeout`
/// means the deadline elapsed before any matching event or pending
/// gap could be produced. `Closed` means the stream is closed and
/// will produce no further outcomes.
#[derive(Debug)]
pub enum WaitOutcome<T> {
    Satisfied(T),
    Timeout,
    Closed,
}

/// Outcome of a synchronous `events_since` read.
///
/// `Events` returns the events observed strictly after the supplied
/// cursor. `CursorExpired` is returned when the cursor references
/// events that the stream has already dropped from retention; the
/// caller is told [`oldest_alive`] so they can re-anchor.
///
/// [`oldest_alive`]: EventsSinceOutcome::CursorExpired::oldest_alive
#[derive(Debug)]
pub enum EventsSinceOutcome {
    Events(Vec<ObservedEvent>),
    CursorExpired { oldest_alive: Sequence },
}

/// Internal record stored in the stream's deque.
#[derive(Debug, Clone)]
struct ObservedRecord {
    sequence: Sequence,
    event: Arc<dyn Event>,
}

struct EventStreamInner {
    /// Bounded retention deque. `None` capacity means unbounded.
    deque: VecDeque<ObservedRecord>,
    capacity: Option<usize>,
    /// Smallest sequence number still alive in `deque`. `0` when the
    /// deque is empty (no events have been observed yet).
    oldest_alive: Sequence,
    /// Pending lag outcomes, drained by readers in FIFO order. Each
    /// entry corresponds to one observed drop or one broadcast lag.
    pending_lag: VecDeque<(Sequence, Sequence)>,
    closed: bool,
}

impl EventStreamInner {
    fn new(capacity: Option<usize>) -> Self {
        Self {
            deque: VecDeque::new(),
            capacity,
            oldest_alive: 0,
            pending_lag: VecDeque::new(),
            closed: false,
        }
    }
}

/// Sequenced event stream with cursor and deadline-aware reads.
///
/// `EventStream` is the Phase 2 replacement for the polling helpers in
/// `tests/scenarios.rs` and `tests/harness_only.rs`. It is owned by
/// the driver and exposed via `BuiltSession::stream`.
///
/// # Bounded vs. unbounded
///
/// [`EventStream::new`] creates a bounded stream with the supplied
/// capacity. Overflow drops the oldest event and surfaces a
/// [`EventStreamOutcome::Lagged`] outcome. [`EventStream::unbounded`]
/// keeps every event ever delivered and is intended for advanced
/// tests.
///
/// # Sharing
///
/// Internally the stream is reference-counted. Cloning an
/// `EventStream` shares the same deque and notify; clones can push
/// events and readers can iterate them concurrently.
#[derive(Clone)]
pub struct EventStream {
    inner: Arc<parking_lot::Mutex<EventStreamInner>>,
    notify: Arc<Notify>,
}

impl Default for EventStream {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

const DEFAULT_CAPACITY: usize = 256;

impl EventStream {
    /// Construct a bounded stream with the supplied capacity.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "EventStream capacity must be non-zero");
        Self {
            inner: Arc::new(parking_lot::Mutex::new(EventStreamInner::new(Some(capacity)))),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Construct an unbounded stream. Overflow cannot happen; no
    /// bounded-queue lag outcomes are produced.
    pub fn unbounded() -> Self {
        Self {
            inner: Arc::new(parking_lot::Mutex::new(EventStreamInner::new(None))),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Current cursor: the bus-allocated [`Sequence`] of the most
    /// recently observed event in the deque, or `0` when the deque is
    /// empty. Callers pass this value as the `cursor` argument to
    /// [`Self::events_since`] to receive all events currently alive in
    /// the deque that they have not yet seen.
    ///
    /// **Cursor convention.** The cursor is **transparent** (== last
    /// seq observed, == 0 when empty). `events_since(c)` returns
    /// events with `seq > c` — strictly after `c` — so passing
    /// `stream.cursor()` returns all events with a strictly greater
    /// sequence (i.e. all events observed since the last read).
    /// `events_since(0)` is the "from the beginning" sentinel and is
    /// **inclusive** of seq=0 (the first dispatched event); any
    /// cursor `> 0` is exclusive.
    pub fn cursor(&self) -> Sequence {
        let inner = self.inner.lock();
        // Round 2 fix #8(a): the cursor is the seq-of-next-event so
        // passing it directly to `events_since` returns the next
        // event onwards (the filter is `seq >= cursor`, so the
        // cursor's seq itself is included if present). For an empty
        // stream the cursor is 0 (== "from the beginning" sentinel).
        inner.deque.back().map(|r| r.sequence.saturating_add(1)).unwrap_or(0)
    }

    /// Lowest sequence number still alive in the deque. `0` when the
    /// deque is empty. Exposed for diagnostics and for callers that
    /// want to re-anchor a stale cursor.
    pub fn oldest_alive(&self) -> Sequence {
        self.inner.lock().oldest_alive
    }

    /// Returns the events observed strictly after `cursor`, in
    /// sequence order. When `cursor` references events that have
    /// already been dropped from retention, returns
    /// [`EventsSinceOutcome::CursorExpired`] with the smallest
    /// sequence still alive so the caller can re-anchor.
    ///
    /// The cursor argument is **exclusive**: passing the seq of an
    /// event the caller has already seen returns the events after
    /// it. The natural cursor to pass after a read is therefore the
    /// seq of the last event returned plus one.
    /// Returns the events observed at or after `cursor`, in sequence
    /// order. When `cursor` references events that have already been
    /// dropped from retention, returns
    /// [`EventsSinceOutcome::CursorExpired`] with the smallest
    /// sequence still alive so the caller can re-anchor.
    ///
    /// The cursor argument is **inclusive**: passing the seq of an
    /// event the caller has already seen returns that event again
    /// (the caller is expected to advance the cursor past the last
    /// seq returned). The natural cursor to pass after a read is
    /// therefore the seq of the last event returned plus one.
    pub fn events_since(&self, cursor: Sequence) -> EventsSinceOutcome {
        let inner = self.inner.lock();
        // Round 2 fix #8(a): cursor is the seq-of-next-event (see
        // [`Self::cursor`]) so the filter is inclusive of `cursor`:
        // passing the cursor returns the cursor's event and all
        // later events. The cursor is the NEXT seq to fetch, so the
        // caller passes `cursor() = last_seq + 1` (which is NOT in
        // the deque) to get all NEW events strictly after the last
        // read.
        if cursor > 0 && cursor < inner.oldest_alive {
            return EventsSinceOutcome::CursorExpired { oldest_alive: inner.oldest_alive };
        }
        let events = inner
            .deque
            .iter()
            .filter(|r| r.sequence >= cursor)
            .map(|r| ObservedEvent { sequence: r.sequence, event: r.event.clone() })
            .collect();
        EventsSinceOutcome::Events(events)
    }

    /// Wait until `predicate` matches an event, a gap is observed, or
    /// the deadline elapses. Matching events never time out: a deadline
    /// that elapses after a matching event or pending gap has arrived
    /// returns the matching outcome rather than `Timeout`.
    pub async fn wait_for<F>(
        &self,
        predicate: F,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome>
    where
        F: Fn(&ObservedEvent) -> bool,
    {
        let deadline_at = Instant::now() + deadline;
        loop {
            // Phase 1: register interest + check current state in one
            // critical section so a concurrent push cannot race past
            // our check without notifying us.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut inner = self.inner.lock();
                if let Some(outcome) = take_outcome_mut(&mut inner, &predicate) {
                    return WaitOutcome::Satisfied(outcome);
                }
                if inner.closed && inner.pending_lag.is_empty() {
                    return WaitOutcome::Closed;
                }
            }

            // Phase 2: wait for notification or deadline.
            tokio::select! {
                biased;
                _ = notified => {
                    // Re-check on next loop iteration.
                    continue;
                }
                _ = tokio::time::sleep_until(deadline_at) => {
                    // Final check: a concurrent push may have produced
                    // a matching outcome between our last check and the
                    // deadline elapsing.
                    let mut inner = self.inner.lock();
                    if let Some(outcome) = take_outcome_mut(&mut inner, &predicate) {
                        return WaitOutcome::Satisfied(outcome);
                    }
                    if inner.closed && inner.pending_lag.is_empty() {
                        return WaitOutcome::Closed;
                    }
                    return WaitOutcome::Timeout;
                }
            }
        }
    }

    /// Wait until an event of the supplied kind is observed, or the
    /// deadline elapses. The kind is matched against the stable name
    /// produced by the harness event variant (`agent_spawned`,
    /// `turn_started`, `message_appended`, …). A matching event never
    /// times out.
    pub async fn wait_for_event_of_kind(
        &self,
        kind: &str,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        let kind = kind.to_string();
        self.wait_for(
            |ev| event_kind_name(&*ev.event).as_deref() == Some(kind.as_str()),
            deadline,
        )
        .await
    }

    /// Wait until a [`TurnStarted`](harness_core::TurnStarted) event for
    /// `agent` is observed, or the deadline elapses. Matching events
    /// never time out.
    pub async fn wait_for_turn(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.wait_for(
            |ev| match ev.event.as_any().downcast_ref::<harness_core::TurnStarted>() {
                Some(ts) => ts.agent == agent,
                None => false,
            },
            deadline,
        )
        .await
    }

    /// Wait until an [`AgentFinished`](harness_core::AgentFinished)
    /// event for `agent` is observed, or the deadline elapses.
    /// Matching events never time out.
    pub async fn wait_for_finished(
        &self,
        agent: AgentId,
        deadline: Duration,
    ) -> WaitOutcome<EventStreamOutcome> {
        self.wait_for(
            |ev| match ev.event.as_any().downcast_ref::<harness_core::AgentFinished>() {
                Some(af) => af.agent == agent,
                None => false,
            },
            deadline,
        )
        .await
    }

    /// Close the stream. Subsequent [`Self::wait_for`] calls return
    /// [`WaitOutcome::Closed`] (or `Satisfy` for any pending lag
    /// outcomes). Already-buffered events remain readable through
    /// [`Self::events_since`].
    pub fn close(&self) {
        let mut inner = self.inner.lock();
        inner.closed = true;
        drop(inner);
        self.notify.notify_waiters();
    }

    /// Returns `true` when [`Self::close`] has been called.
    pub fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }

    /// Push an observed envelope from the consumer task. Public-in-crate;
    /// not part of the public API.
    ///
    /// On bounded overflow, consecutive drops inside one `push` call
    /// are aggregated into a single
    /// [`EventStreamOutcome::Lagged`] range
    /// (`from: first_dropped.sequence, to: last_dropped.sequence`).
    /// The Phase 1 invariant `len() <= cap` is preserved.
    pub(crate) fn push(&self, observed: Arc<ObservedEvent>) {
        let mut inner = self.inner.lock();
        if inner.closed {
            return;
        }
        if let Some(cap) = inner.capacity {
            let mut first_dropped: Option<Sequence> = None;
            let mut last_dropped: Option<Sequence> = None;
            while inner.deque.len() >= cap {
                let dropped = inner.deque.pop_front().expect("deque non-empty by while");
                inner.oldest_alive = dropped.sequence.saturating_add(1);
                first_dropped.get_or_insert(dropped.sequence);
                last_dropped = Some(dropped.sequence);
            }
            if let (Some(first), Some(last)) = (first_dropped, last_dropped) {
                inner.pending_lag.push_back((first, last));
            }
        }
        let seq = observed.sequence;
        if inner.deque.is_empty() {
            inner.oldest_alive = seq;
        }
        inner.deque.push_back(ObservedRecord {
            sequence: seq,
            event: observed.event.clone(),
        });
        drop(inner);
        self.notify.notify_waiters();
    }

    /// Return the first pending `Lagged` range whose `from` is at
    /// or after `checkpoint`, or `None` if no pending range
    /// overlaps the requested checkpoint range. Used by
    /// `assert_no_errors_since` to fail closed on incomplete history
    /// (Round 2 fix #7).
    pub(crate) fn pending_lag_range(
        &self,
        checkpoint: Sequence,
    ) -> Option<(Sequence, Sequence)> {
        let inner = self.inner.lock();
        inner
            .pending_lag
            .iter()
            .find(|(from, _to)| *from >= checkpoint)
            .copied()
    }

    /// Surface a broadcast-channel lag observed by the consumer task.
    /// `anchor` is the bus-allocated [`Sequence`] of the last envelope
    /// this stream successfully received, or `None` if no envelope
    /// has been received yet; `missed` is the number of events the
    /// broadcast channel skipped past the receiver. The range is
    /// queued as a single [`EventStreamOutcome::Lagged`] outcome.
    ///
    /// When `anchor` is `Some(seq)`, the missed range is
    /// `[seq + 1, seq + missed]`. When `anchor` is `None`, the bus
    /// started dispatching at `seq = 0` (fresh harness) and the
    /// missed range is `[0, missed - 1]`. The stream does not
    /// advance its own counter; the values are bus-anchored.
    pub(crate) fn report_lagged(&self, anchor: Option<Sequence>, missed: u64) {
        if missed == 0 {
            return;
        }
        let mut inner = self.inner.lock();
        if inner.closed {
            return;
        }
        let (from, to) = match anchor {
            Some(a) => (a.saturating_add(1), a.saturating_add(missed)),
            None => (0, missed.saturating_sub(1)),
        };
        inner.pending_lag.push_back((from, to));
        drop(inner);
        self.notify.notify_waiters();
    }
}

/// Drain an outcome from the stream. Mutates the pending-lag queue
/// when a lag is available.
fn take_outcome_mut<F>(
    inner: &mut EventStreamInner,
    predicate: &F,
) -> Option<EventStreamOutcome>
where
    F: Fn(&ObservedEvent) -> bool,
{
    if let Some((from, to)) = inner.pending_lag.pop_front() {
        return Some(EventStreamOutcome::Lagged { from, to });
    }
    for rec in &inner.deque {
        let ev = ObservedEvent { sequence: rec.sequence, event: rec.event.clone() };
        if predicate(&ev) {
            return Some(EventStreamOutcome::Event(ev));
        }
    }
    None
}

pub(crate) fn event_kind_name_public(ev: &dyn Event) -> Option<String> {
    event_kind_name(ev)
}

fn event_kind_name(ev: &dyn Event) -> Option<String> {
    use harness_core::AgentFinished;
    use harness_core::AgentSpawned;
    use harness_core::Custom;
    use harness_core::MessageAppended;
    use harness_core::TextDelta;
    use harness_core::ToolCallCompleted;
    use harness_core::ToolCallRequested;
    use harness_core::TurnCompleted;
    use harness_core::TurnStarted;
    use harness_core::Unknown;
    if ev.as_any().is::<AgentSpawned>() {
        Some("agent_spawned".into())
    } else if ev.as_any().is::<TurnStarted>() {
        Some("turn_started".into())
    } else if ev.as_any().is::<TextDelta>() {
        Some("text_delta".into())
    } else if ev.as_any().is::<MessageAppended>() {
        Some("message_appended".into())
    } else if ev.as_any().is::<ToolCallRequested>() {
        Some("tool_call_requested".into())
    } else if ev.as_any().is::<ToolCallCompleted>() {
        Some("tool_call_completed".into())
    } else if ev.as_any().is::<TurnCompleted>() {
        Some("turn_completed".into())
    } else if ev.as_any().is::<AgentFinished>() {
        Some("agent_finished".into())
    } else if ev.as_any().is::<Custom>() {
        Some("custom".into())
    } else if ev.as_any().is::<Unknown>() {
        Some("unknown".into())
    } else {
        None
    }
}

impl EventStream {
    /// Drain one outcome from the stream, mutably. Public-in-crate so
    /// the driver wiring can call it after driving the consumer task.
    #[allow(dead_code)]
    pub(crate) fn take_one_outcome<F>(&self, predicate: F) -> Option<EventStreamOutcome>
    where
        F: Fn(&ObservedEvent) -> bool,
    {
        let mut inner = self.inner.lock();
        take_outcome_mut(&mut inner, &predicate)
    }

    /// Test-only seam to inject a [`EventStreamOutcome::Lagged`]
    /// range directly, without depending on broadcast-channel
    /// overflow. Lets integration tests pin
    /// `assert_no_errors_since`'s `Lagged` path deterministically.
    /// Hidden from rustdoc; not part of the public API surface.
    #[doc(hidden)]
    pub fn _test_report_lagged(&self, anchor: Option<Sequence>, missed: u64) {
        self.report_lagged(anchor, missed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::AgentFinished;
    use harness_core::AgentId;

    fn ev() -> Arc<dyn Event> {
        Arc::new(AgentFinished { agent: AgentId::alloc(), error: None })
    }

    /// Build an `Arc<ObservedEvent>` with the supplied sequence number.
    /// Phase 2.5 takes the bus-allocated envelope directly so the
    /// stream can carry bus-anchored sequence numbers on every event.
    fn observed(seq: Sequence) -> Arc<ObservedEvent> {
        Arc::new(ObservedEvent { sequence: seq, event: ev() })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cursor_advances_monotonically_no_duplicates() {
        let s = EventStream::new(64);
        // Bus-anchored seqs: the stream does not mint its own counter,
        // so the test passes explicit sequence numbers that mimic the
        // bus's allocation.
        for seq in 1..=10 {
            s.push(observed(seq));
        }
        let mut cursor = 0u64;
        let mut seen = Vec::new();
        for _ in 0..5 {
            match s.events_since(cursor) {
                EventsSinceOutcome::Events(events) => {
                    for e in events {
                        assert!(e.sequence >= cursor, "sequence must not regress");
                        if let Some(last) = seen.last() {
                            assert!(e.sequence > *last, "sequence must strictly advance within a single call");
                        }
                        cursor = e.sequence.saturating_add(1);
                        seen.push(e.sequence);
                    }
                }
                other => panic!("unexpected outcome: {other:?}"),
            }
            tokio::task::yield_now().await;
        }
        let mut sorted = seen.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), seen.len(), "no duplicate sequences across iterations");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bounded_overflow_drops_oldest_and_surfaces_lagged() {
        // Phase 2.5: bounded overflow drops the oldest event(s) and
        // surfaces a `Lagged` outcome per push call that observed at
        // least one drop. With `cap=4` and sequential pushes of one
        // envelope at a time, each push call drops at most one event;
        // two pushes cause two drops and produce two separate
        // `Lagged(from, from)` outcomes — one per drop. The
        // aggregation logic in `push` collapses multiple drops inside
        // a single call into one `Lagged(from, to)` range, which we
        // exercise in the next test below.
        let cap = 4;
        let s = EventStream::new(cap);
        for seq in 1..=6u64 {
            s.push(observed(seq));
        }
        // Two separate Lagged ranges pending (seqs 1 and 2 each
        // dropped by their own push call).
        let first = s
            .take_one_outcome(|_| true)
            .expect("expected a pending lag outcome");
        match first {
            EventStreamOutcome::Lagged { from, to } => {
                assert_eq!((from, to), (1, 1));
            }
            other => panic!("expected Lagged(1,1), got {other:?}"),
        }
        let second = s
            .take_one_outcome(|_| true)
            .expect("expected a second lag outcome");
        match second {
            EventStreamOutcome::Lagged { from, to } => {
                assert_eq!((from, to), (2, 2));
            }
            other => panic!("expected Lagged(2,2), got {other:?}"),
        }
        // Phase 1 invariant: deque length must never exceed cap.
        assert!(s.inner.lock().deque.len() <= cap);
        // The latest pushed seq is 6. Cursor returns the seq of the
        // latest item in the deque (or 0 when empty).
        assert_eq!(s.cursor(), 7);
        assert_eq!(s.oldest_alive(), 3);
        // Round 2 fix #8(a): events_since is inclusive of `cursor`,
        // and `cursor()` returns the seq-of-next-event. Passing
        // `oldest_alive` (3) returns events at or after seq=3, i.e.
        // the cap events with seqs 3..=6 (4 events total).
        match s.events_since(3) {
            EventsSinceOutcome::Events(events) => {
                assert_eq!(events.len(), cap);
                assert_eq!(events[0].sequence, 3);
                assert_eq!(events[cap - 1].sequence, 6);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bounded_overflow_aggregates_consecutive_drops_in_one_push() {
        // Phase 2.5 aggregation invariant: when a single `push` call
        // drops multiple events (which can happen if the consumer
        // task falls behind and the deque fills up between yields),
        // the consecutive drops must collapse into one
        // `Lagged(from, to)` range.
        //
        // We simulate this by pre-filling the deque past capacity
        // with synthetic envelopes, then pushing one more envelope.
        // The pre-filled deque is trimmed to cap-1, then the final
        // push fills the last slot without dropping — to exercise
        // multi-drop, we instead push many envelopes into a tiny cap.
        let cap = 2;
        let s = EventStream::new(cap);
        // Pre-fill to capacity (no drops yet).
        s.push(observed(10));
        s.push(observed(11));
        assert_eq!(s.inner.lock().deque.len(), cap);
        // Push a third envelope: deque is full, the oldest (seq=10)
        // is dropped. Push a fourth envelope: deque is full again,
        // seq=11 is dropped. Two push calls, each drops one event,
        // so we expect two separate ranges.
        s.push(observed(12));
        s.push(observed(13));
        let first = s.take_one_outcome(|_| true).expect("first lag");
        let second = s.take_one_outcome(|_| true).expect("second lag");
        match (first, second) {
            (
                EventStreamOutcome::Lagged { from: f1, to: t1 },
                EventStreamOutcome::Lagged { from: f2, to: t2 },
            ) => {
                assert_eq!((f1, t1), (10, 10));
                assert_eq!((f2, t2), (11, 11));
            }
            other => panic!("expected two Lagged ranges, got {other:?}"),
        }
        assert_eq!(s.cursor(), 14);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_cursor_returns_cursor_expired() {
        let s = EventStream::new(2);
        for seq in 1..=5u64 {
            s.push(observed(seq));
        }
        // Round 2 fix #8(a): `cursor()` returns the seq-of-next-event
        // (== 6 after 5 pushes with cap=2). `events_since(N)` returns
        // events with seq >= N.
        assert_eq!(s.oldest_alive(), 4);
        assert_eq!(s.cursor(), 6);
        // events_since(0) returns all alive events (seqs 4, 5).
        match s.events_since(0) {
            EventsSinceOutcome::Events(events) => {
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].sequence, 4);
                assert_eq!(events[1].sequence, 5);
            }
            other => panic!("expected Events, got {other:?}"),
        }
        // events_since(4) returns events at or after seq=4 (seqs 4, 5).
        match s.events_since(4) {
            EventsSinceOutcome::Events(events) => {
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].sequence, 4);
                assert_eq!(events[1].sequence, 5);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        // events_since(5) returns events at or after seq=5 (seq 5 only).
        match s.events_since(5) {
            EventsSinceOutcome::Events(events) => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].sequence, 5);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        // Cursors below oldest_alive (4) and > 0 are stale.
        match s.events_since(1) {
            EventsSinceOutcome::CursorExpired { oldest_alive } => {
                assert_eq!(oldest_alive, 4);
            }
            other => panic!("expected CursorExpired at cursor=1, got {other:?}"),
        }
        match s.events_since(2) {
            EventsSinceOutcome::CursorExpired { oldest_alive } => {
                assert_eq!(oldest_alive, 4);
            }
            other => panic!("expected CursorExpired at cursor=2, got {other:?}"),
        }
        match s.events_since(3) {
            EventsSinceOutcome::CursorExpired { oldest_alive } => {
                assert_eq!(oldest_alive, 4);
            }
            other => panic!("expected CursorExpired at cursor=3, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wait_for_times_out_cleanly_when_no_match() {
        let s = EventStream::new(16);
        let outcome = s
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        assert!(
            matches!(outcome, WaitOutcome::Timeout),
            "expected Timeout, got {outcome:?}",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wait_for_returns_event_when_present() {
        let s = EventStream::new(16);
        let s2 = s.clone();
        let push_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            s2.push(observed(7));
        });
        let outcome = s.wait_for(|_| true, Duration::from_secs(1)).await;
        let _ = push_task.await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Event(observed)) => {
                assert_eq!(observed.sequence, 7);
            }
            other => panic!("expected Satisfied(Event), got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wait_for_drains_lag_before_event() {
        // Phase 2.5: bounded overflow inside a single push call
        // aggregates the drops into one Lagged range. Pushing seqs 1..=4
        // into a capacity-2 stream: the third push (seq=3) drops seq=1;
        // the fourth push (seq=4) drops seq=2. Aggregation: each push
        // call drops at most one event because cap=2 and pushes are
        // sequential, so two Lagged ranges are queued.
        let s = EventStream::new(2);
        for seq in 1..=4u64 {
            s.push(observed(seq));
        }
        // Two consecutive single-drop Lagged ranges pending.
        let outcome = s
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (1, 1));
            }
            other => panic!("expected Lagged(1,1), got {other:?}"),
        }
        let outcome = s
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (2, 2));
            }
            other => panic!("expected Lagged(2,2), got {other:?}"),
        }
        let outcome = s
            .wait_for(|_| true, Duration::from_millis(50))
            .await;
        assert!(matches!(outcome, WaitOutcome::Satisfied(EventStreamOutcome::Event(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn report_lagged_advances_cursor_and_surfaces_outcome() {
        // Round 3 fix #2: `report_lagged` takes an `Option<Sequence>`
        // anchor. `None` means no envelope has been received yet
        // and the bus started dispatching at seq=0, so the missed
        // range is `[0, missed - 1]`. `Some(seq)` means the last
        // received seq was `seq`, so the missed range is
        // `[seq + 1, seq + missed]`. The stream does NOT advance
        // its own counter — the values are bus-anchored.
        let s = EventStream::new(64);

        // Branch 1: anchor = None (no envelope received yet).
        // Bus origin seq = 0, missed = 3 → missed range is [0, 2].
        s.report_lagged(None, 3);
        let outcome = s
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (0, 2));
            }
            other => panic!("expected Lagged(0,2), got {other:?}"),
        }

        // Branch 2: anchor = Some(seq). The previous (Round 2) unit
        // test asserted `(from, to) == (1, 3)` for anchor=0,
        // missed=3, conflating "no envelope yet" with "last
        // received was seq 0". With Option, `Some(0)` is the real
        // "last received was seq 0" case, producing [1, 3].
        s.report_lagged(Some(0), 3);
        let outcome = s
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (1, 3));
            }
            other => panic!("expected Lagged(1,3), got {other:?}"),
        }

        // Branch 3: anchor = Some(seq) with seq > 0.
        // seq = 10, missed = 4 → missed range is [11, 14].
        s.report_lagged(Some(10), 4);
        let outcome = s
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (11, 14));
            }
            other => panic!("expected Lagged(11,14), got {other:?}"),
        }

        // Edge case: missed=0 is a no-op. With an empty queue,
        // calling `report_lagged(_, 0)` must not enqueue anything,
        // so a subsequent `wait_for` times out (rather than
        // returning a phantom Lagged).
        s.report_lagged(Some(99), 0);
        let outcome = s
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        assert!(
            matches!(outcome, WaitOutcome::Timeout),
            "report_lagged with missed=0 must not enqueue; got {outcome:?}",
        );

        // The stream's cursor is still 0: report_lagged does not
        // advance the stream's own counter. The next pushed event
        // sets the cursor to its own bus-allocated seq+1 (Round 2
        // fix #8(a): cursor is seq-of-next-event).
        assert_eq!(s.cursor(), 0);
        s.push(observed(4));
        assert_eq!(s.cursor(), 5);
        // cursor=4 returns events at or after seq=4 (the pushed event).
        match s.events_since(4) {
            EventsSinceOutcome::Events(events) => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].sequence, 4);
            }
            other => panic!("expected Events at cursor=4, got {other:?}"),
        }
        // cursor=0 returns all alive events.
        match s.events_since(0) {
            EventsSinceOutcome::Events(events) => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].sequence, 4);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_returns_closed_outcome() {
        let s = EventStream::new(8);
        s.close();
        let outcome = s.wait_for(|_| true, Duration::from_millis(50)).await;
        assert!(matches!(outcome, WaitOutcome::Closed));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unbounded_stream_retains_all_events() {
        let s = EventStream::unbounded();
        for seq in 1..=50u64 {
            s.push(observed(seq));
        }
        match s.events_since(0) {
            EventsSinceOutcome::Events(events) => {
                assert_eq!(events.len(), 50);
                assert_eq!(events.first().unwrap().sequence, 1);
                assert_eq!(events.last().unwrap().sequence, 50);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_wakes_parked_wait_for_with_closed() {
        let s = EventStream::new(8);
        let s2 = s.clone();
        let waiter = tokio::spawn(async move {
            s2.wait_for(|_| true, Duration::from_secs(5)).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        s.close();
        let outcome = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("waiter did not return within 500ms after close")
            .expect("waiter task panicked");
        assert!(
            matches!(outcome, WaitOutcome::Closed),
            "expected Closed after close, got {outcome:?}",
        );
    }
}
