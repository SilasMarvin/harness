//! Sequenced event stream with checkpoint cursors and typed gap outcomes.
//!
//! `EventStream` is the sequenced-event surface for `harness-driver`.
//! Callers read it through an opaque [`EventCursor`] instead of raw
//! sequence arithmetic. The cursor distinguishes [`EventCursor::Start`]
//! (nothing observed yet) from [`EventCursor::After`] (every event at
//! or before `seq` has been observed), so sequence `0` is never
//! confused with the empty-from-start sentinel.
//!
//! Gaps (broadcast lag, bounded-queue overflow) surface as
//! [`EventStreamOutcome::Lagged`] outcomes. A cursor that references
//! events the stream has dropped from retention surfaces as
//! [`EventsAfterOutcome::CursorExpired`] with the smallest sequence
//! still alive. Stream-owned retention loss is tracked separately
//! from `oldest_alive`, so a stream whose first observed global
//! sequence is greater than `0` is not treated as expired merely
//! because `oldest_alive > 0`; `EventCursor::Start` expires only when
//! the stream has actually dropped retained history.
//!
//! [`EventStream::checkpoint`] captures the position after all
//! currently observed events. [`EventStream::events_after`]
//! performs an exclusive read and returns the advanced cursor with
//! the batch so callers never add to a sequence themselves. Raw
//! [`Sequence`] values remain on [`ObservedEvent`] for diagnostics,
//! journal cross-reference, and inter-component correlation.
//!
//! # Wiring
//!
//! The stream is fed by a consumer task that reads from the harness's
//! broadcast channel (see `DriverSessionBuilder::try_build`). Each
//! delivered event is tagged with a bus-allocated [`Sequence`] and
//! appended to the stream's bounded deque. When the broadcast channel
//! reports `TryRecvError::Lagged(n)`, the consumer queues a single
//! [`EventStreamOutcome::Lagged`] outcome that aggregates the gap.
//!
//! # Retention
//!
//! The default constructor is bounded with capacity 256. Overflow
//! drops the oldest event; each dropped event surfaces exactly one
//! [`EventStreamOutcome::Lagged`] outcome before the next real event
//! becomes visible. The unbounded constructor
//! [`EventStream::unbounded`] is reserved for advanced tests that
//! need to retain the full history.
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

/// Opaque read position for an [`EventStream`].
///
/// The cursor is **not bound to a particular stream**: every
/// variant is a self-contained value that callers may copy, store,
/// and pass back to [`EventStream::events_after`]. Harness sequences
/// are global, so a cursor produced by one stream is meaningful as
/// a checkpoint against any other stream attached to the same
/// harness.
///
/// Callers must not perform arithmetic on a cursor. The two
/// variants model distinct positions:
///
/// - [`EventCursor::Start`] means "no events have been observed yet" — the empty-from-start
///   sentinel. `Start` is distinct from `After(0)` because sequence `0` is a valid first event;
///   `After(0)` requests events strictly after seq 0.
/// - [`EventCursor::After`] means "every event at or before `seq` has been observed". An exclusive
///   read at `After(seq)` returns events with sequence strictly greater than `seq`.
///
/// The cursor is `Copy`; cloning is cheap and intentional.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventCursor {
    /// The position before any observed event. When retained history
    /// is complete, `events_after(Start)` returns every observed event,
    /// including the valid first sequence `0`.
    Start,
    /// The position immediately after the event with sequence
    /// `seq`. An exclusive read at this cursor returns events with
    /// sequence strictly greater than `seq`.
    After(Sequence),
}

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

/// Outcome of an exclusive `events_after` read.
///
/// `Events` carries the events observed strictly after the supplied
/// cursor along with the advanced cursor that callers should pass
/// on the next read. `CursorExpired` is returned when the cursor
/// references events that the stream has already dropped from
/// retention; the caller is told [`oldest_alive`](Self::CursorExpired::oldest_alive)
/// so they can re-anchor.
#[derive(Debug)]
pub enum EventsAfterOutcome {
    /// The requested read succeeded. `events` holds the events
    /// observed strictly after the caller's cursor, in sequence
    /// order. `next` is the cursor that callers should pass to the
    /// next `events_after` call to receive the events that follow
    /// this batch; passing `next` is the only cursor advance that
    /// the API exposes.
    Events { events: Vec<ObservedEvent>, next: EventCursor },
    /// The cursor references events that have been dropped from
    /// retention. The caller is told the smallest sequence still
    /// alive so they can re-anchor with
    /// [`EventCursor::After`] if appropriate.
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
    /// Smallest sequence number still alive in `deque`. `0` when
    /// the deque is empty (no events have been observed yet).
    oldest_alive: Sequence,
    /// True after the stream has dropped at least one event from
    /// retention at any point in its lifetime. Reset to false on
    /// creation. When false, [`EventCursor::Start`] is a valid
    /// cursor; when true, `Start` expires because the stream no
    /// longer retains the events that "start" referred to.
    has_dropped_history: bool,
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
            has_dropped_history: false,
            pending_lag: VecDeque::new(),
            closed: false,
        }
    }

    /// True when an exclusive read at `cursor` is satisfiable. `Start`
    /// is valid iff the stream has never dropped history. `After(seq)`
    /// is valid iff the first requested sequence is still retained.
    fn cursor_valid(&self, cursor: EventCursor) -> bool {
        match cursor {
            EventCursor::Start => !self.has_dropped_history,
            EventCursor::After(seq) => self.oldest_alive == 0 || seq >= self.oldest_alive - 1,
        }
    }

    /// The sequence of the most recently pushed event in the deque,
    /// or `None` when the deque is empty.
    fn last_seq(&self) -> Option<Sequence> {
        self.deque.back().map(|r| r.sequence)
    }
}

/// Sequenced event stream with checkpoint cursors and deadline-aware
/// reads.
///
/// `EventStream` is the in-memory retention surface for the
/// driver. It is owned by the driver and exposed via
/// `BuiltSession::stream` / `HarnessSession::stream` / `TuiSession::stream`
/// / `AttachedSession::stream`.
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

    /// Capture the position after all currently observed events.
    ///
    /// Returns [`EventCursor::Start`] when the stream has not
    /// observed any events, and [`EventCursor::After(seq)`] when
    /// the stream has observed events up to and including `seq`.
    /// The returned cursor is suitable for [`Self::events_after`]
    /// and is the canonical replacement for raw `Sequence`
    /// arithmetic.
    pub fn checkpoint(&self) -> EventCursor {
        let inner = self.inner.lock();
        match inner.last_seq() {
            Some(seq) => EventCursor::After(seq),
            None => EventCursor::Start,
        }
    }

    /// Lowest sequence number still alive in the deque. `0` when
    /// the deque is empty. Exposed for diagnostics.
    pub fn oldest_alive(&self) -> Sequence {
        self.inner.lock().oldest_alive
    }

    /// Return the cursor immediately before the oldest retained event.
    ///
    /// This is an explicit best-effort recovery point for diagnostics
    /// that intentionally accept incomplete history after
    /// [`EventsAfterOutcome::CursorExpired`]. Normal correctness checks
    /// should propagate expiration instead of re-anchoring.
    pub fn retained_start(&self) -> EventCursor {
        let inner = self.inner.lock();
        match inner.deque.front().map(|record| record.sequence) {
            Some(0) | None => EventCursor::Start,
            Some(sequence) => EventCursor::After(sequence - 1),
        }
    }

    /// Returns the events observed strictly after `cursor`, in
    /// sequence order, along with the advanced cursor that callers
    /// should pass to the next read.
    ///
    /// `events_after(Start)` returns every alive event when retention
    /// has not dropped anything. When `Start` or another cursor refers
    /// to dropped history, the read fails with `CursorExpired`; callers
    /// that intentionally want a best-effort retained snapshot can
    /// re-anchor with [`Self::retained_start`].
    ///
    /// When `cursor` references events that the stream has already
    /// dropped from retention, returns
    /// [`EventsAfterOutcome::CursorExpired`] with the smallest
    /// sequence still alive so the caller can re-anchor.
    pub fn events_after(&self, cursor: EventCursor) -> EventsAfterOutcome {
        let inner = self.inner.lock();
        let oldest_alive = inner.oldest_alive;
        if !inner.cursor_valid(cursor) {
            return EventsAfterOutcome::CursorExpired { oldest_alive };
        }
        let mut events = Vec::new();
        let mut last_observed = None;
        for rec in &inner.deque {
            let include = match cursor {
                EventCursor::Start => true,
                EventCursor::After(seq) => rec.sequence > seq,
            };
            if include {
                events.push(ObservedEvent { sequence: rec.sequence, event: rec.event.clone() });
                last_observed = Some(rec.sequence);
            }
        }
        let next = match last_observed {
            Some(seq) => EventCursor::After(seq),
            None => cursor,
        };
        EventsAfterOutcome::Events { events, next }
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
            // Register interest on the notify and re-check current
            // state in one critical section so a concurrent push
            // cannot race past our check without notifying us.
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

            // Wait for the next notify or until the deadline elapses.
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
        self.wait_for(|ev| event_kind_name(&*ev.event).as_deref() == Some(kind.as_str()), deadline)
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
    /// [`Self::events_after`].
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
    /// The deque length invariant `len() <= cap` is preserved.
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
                inner.has_dropped_history = true;
            }
        }
        let seq = observed.sequence;
        if inner.deque.is_empty() {
            inner.oldest_alive = seq;
        }
        inner.deque.push_back(ObservedRecord { sequence: seq, event: observed.event.clone() });
        drop(inner);
        self.notify.notify_waiters();
    }

    /// Return the first pending `Lagged` range that overlaps the
    /// cursor's request range, or `None` if no pending range
    /// overlaps.
    ///
    /// `Start` requests events with `sequence >= oldest_alive`, so a
    /// lag `[from, to]` overlaps when `to >= oldest_alive`.
    /// `After(seq)` requests events with `sequence > seq`, so a lag
    /// overlaps when `to > seq`. Used by `assert_no_errors_since` to
    /// fail closed on incomplete history: a cursor that overlaps with
    /// a pending gap cannot certify "no errors since cursor" because
    /// the gapped events are missing from retention.
    pub(crate) fn pending_lag_range(&self, cursor: EventCursor) -> Option<(Sequence, Sequence)> {
        let inner = self.inner.lock();
        match cursor {
            EventCursor::Start => {
                let oldest_alive = inner.oldest_alive;
                inner.pending_lag.iter().find(|(_from, to)| *to >= oldest_alive).copied()
            }
            EventCursor::After(seq) => {
                inner.pending_lag.iter().find(|(_from, to)| *to > seq).copied()
            }
        }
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
fn take_outcome_mut<F>(inner: &mut EventStreamInner, predicate: &F) -> Option<EventStreamOutcome>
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
    use harness_core::ReasoningDelta;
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
    } else if ev.as_any().is::<ReasoningDelta>() {
        Some("reasoning_delta".into())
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
    use harness_core::AgentFinished;
    use harness_core::AgentId;

    use super::*;

    fn ev() -> Arc<dyn Event> {
        Arc::new(AgentFinished { agent: AgentId::alloc(), error: None })
    }

    /// Build an `Arc<ObservedEvent>` with the supplied sequence number.
    fn observed(seq: Sequence) -> Arc<ObservedEvent> {
        Arc::new(ObservedEvent { sequence: seq, event: ev() })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn checkpoint_on_empty_stream_is_start() {
        let s = EventStream::new(64);
        assert_eq!(s.checkpoint(), EventCursor::Start);
        assert!(!s.inner.lock().has_dropped_history);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn checkpoint_advances_after_first_event() {
        let s = EventStream::new(64);
        s.push(observed(0));
        assert_eq!(s.checkpoint(), EventCursor::After(0));
        // The cursor returned by `events_after` must equal the
        // stream's checkpoint after reading every alive event.
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].sequence, 0);
                assert_eq!(next, s.checkpoint());
            }
            other => panic!("expected Events, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn events_after_is_exclusive_for_first_sequence_zero() {
        // Sequence 0 is a valid event. The cursor `After(0)` MUST
        // exclude it; `Start` MUST include it.
        let s = EventStream::new(64);
        s.push(observed(0));
        s.push(observed(1));
        s.push(observed(2));
        match s.events_after(EventCursor::After(0)) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].sequence, 1);
                assert_eq!(events[1].sequence, 2);
                assert_eq!(next, EventCursor::After(2));
            }
            other => panic!("expected Events at After(0), got {other:?}"),
        }
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 3);
                assert_eq!(events[0].sequence, 0);
                assert_eq!(next, EventCursor::After(2));
            }
            other => panic!("expected Events at Start, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cursor_advances_monotonically_no_duplicates() {
        let s = EventStream::new(64);
        for seq in 1..=10 {
            s.push(observed(seq));
        }
        let mut cursor = EventCursor::Start;
        let mut seen = Vec::new();
        for _ in 0..5 {
            match s.events_after(cursor) {
                EventsAfterOutcome::Events { events, next } => {
                    for e in events {
                        if let Some(last) = seen.last() {
                            assert!(
                                e.sequence > *last,
                                "sequence must strictly advance within a single call"
                            );
                        }
                        seen.push(e.sequence);
                    }
                    cursor = next;
                }
                other => panic!("unexpected outcome: {other:?}"),
            }
            tokio::task::yield_now().await;
        }
        let mut sorted = seen.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), seen.len(), "no duplicate sequences across iterations");
        assert_eq!(cursor, EventCursor::After(10));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn empty_events_after_keeps_input_cursor() {
        // When no events are returned, the next cursor equals the
        // input cursor so callers don't accidentally advance.
        let s = EventStream::new(64);
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::Events { events, next } => {
                assert!(events.is_empty());
                assert_eq!(next, EventCursor::Start);
            }
            other => panic!("expected Events, got {other:?}"),
        }
        match s.events_after(EventCursor::After(7)) {
            EventsAfterOutcome::Events { events, next } => {
                assert!(events.is_empty());
                assert_eq!(next, EventCursor::After(7));
            }
            other => panic!("expected Events, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn first_observed_global_sequence_above_zero_keeps_start_valid() {
        // A stream that was attached after the bus had already
        // dispatched seq 0..=4 must still accept `Start` as a
        // cursor; `oldest_alive == 5` is not by itself a sign of
        // dropped retention.
        let s = EventStream::new(64);
        for seq in 5..=9 {
            s.push(observed(seq));
        }
        assert_eq!(s.oldest_alive(), 5);
        assert!(!s.inner.lock().has_dropped_history);
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 5);
                assert_eq!(events[0].sequence, 5);
                assert_eq!(next, EventCursor::After(9));
            }
            other => panic!("expected Events at Start, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bounded_overflow_drops_oldest_and_surfaces_lagged() {
        let cap = 4;
        let s = EventStream::new(cap);
        for seq in 1..=6u64 {
            s.push(observed(seq));
        }
        let first = s.take_one_outcome(|_| true).expect("expected a pending lag outcome");
        match first {
            EventStreamOutcome::Lagged { from, to } => {
                assert_eq!((from, to), (1, 1));
            }
            other => panic!("expected Lagged(1,1), got {other:?}"),
        }
        let second = s.take_one_outcome(|_| true).expect("expected a second lag outcome");
        match second {
            EventStreamOutcome::Lagged { from, to } => {
                assert_eq!((from, to), (2, 2));
            }
            other => panic!("expected Lagged(2,2), got {other:?}"),
        }
        assert!(s.inner.lock().deque.len() <= cap);
        assert_eq!(s.checkpoint(), EventCursor::After(6));
        assert_eq!(s.oldest_alive(), 3);
        assert!(s.inner.lock().has_dropped_history);
        match s.events_after(EventCursor::After(2)) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), cap);
                assert_eq!(events[0].sequence, 3);
                assert_eq!(events[cap - 1].sequence, 6);
                assert_eq!(next, EventCursor::After(6));
            }
            other => panic!("expected Events at After(2), got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bounded_overflow_aggregates_consecutive_drops_in_one_push() {
        let cap = 2;
        let s = EventStream::new(cap);
        s.push(observed(10));
        s.push(observed(11));
        assert_eq!(s.inner.lock().deque.len(), cap);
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
        assert_eq!(s.checkpoint(), EventCursor::After(13));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_cursor_returns_cursor_expired() {
        let s = EventStream::new(2);
        for seq in 1..=5u64 {
            s.push(observed(seq));
        }
        assert_eq!(s.oldest_alive(), 4);
        assert!(s.inner.lock().has_dropped_history);
        assert_eq!(s.checkpoint(), EventCursor::After(5));
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::CursorExpired { oldest_alive } => {
                assert_eq!(oldest_alive, 4);
            }
            other => panic!("expected CursorExpired at Start, got {other:?}"),
        }
        match s.events_after(EventCursor::After(0)) {
            EventsAfterOutcome::CursorExpired { oldest_alive } => {
                assert_eq!(oldest_alive, 4);
            }
            other => panic!("expected CursorExpired at After(0), got {other:?}"),
        }
        match s.events_after(EventCursor::After(2)) {
            EventsAfterOutcome::CursorExpired { oldest_alive } => {
                assert_eq!(oldest_alive, 4);
            }
            other => panic!("expected CursorExpired at After(2), got {other:?}"),
        }
        match s.events_after(EventCursor::After(3)) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].sequence, 4);
                assert_eq!(events[1].sequence, 5);
                assert_eq!(next, EventCursor::After(5));
            }
            other => panic!("expected Events at After(3), got {other:?}"),
        }
        match s.events_after(EventCursor::After(4)) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].sequence, 5);
                assert_eq!(next, EventCursor::After(5));
            }
            other => panic!("expected Events at After(4), got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_becomes_expired_only_after_actual_drop() {
        let s = EventStream::new(2);
        // Before any drop, Start is valid.
        s.push(observed(0));
        s.push(observed(1));
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::Events { events, .. } => {
                assert_eq!(events.len(), 2);
            }
            other => panic!("Start should be valid before drop, got {other:?}"),
        }
        // A drop flips `has_dropped_history` and expires Start.
        s.push(observed(2));
        assert!(s.inner.lock().has_dropped_history);
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::CursorExpired { oldest_alive } => {
                assert_eq!(oldest_alive, 1);
            }
            other => panic!("Start should be expired after drop, got {other:?}"),
        }
        // The explicit best-effort retained start reads the alive
        // window after the fail-closed Start cursor expires.
        match s.events_after(s.retained_start()) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].sequence, 1);
                assert_eq!(next, EventCursor::After(2));
            }
            other => panic!("expected Events at After(0), got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wait_for_times_out_cleanly_when_no_match() {
        let s = EventStream::new(16);
        let outcome = s.wait_for(|_| false, Duration::from_millis(50)).await;
        assert!(matches!(outcome, WaitOutcome::Timeout), "expected Timeout, got {outcome:?}",);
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
        let s = EventStream::new(2);
        for seq in 1..=4u64 {
            s.push(observed(seq));
        }
        let outcome = s.wait_for(|_| false, Duration::from_millis(50)).await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (1, 1));
            }
            other => panic!("expected Lagged(1,1), got {other:?}"),
        }
        let outcome = s.wait_for(|_| false, Duration::from_millis(50)).await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (2, 2));
            }
            other => panic!("expected Lagged(2,2), got {other:?}"),
        }
        let outcome = s.wait_for(|_| true, Duration::from_millis(50)).await;
        assert!(matches!(outcome, WaitOutcome::Satisfied(EventStreamOutcome::Event(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn report_lagged_advances_cursor_and_surfaces_outcome() {
        let s = EventStream::new(64);

        // Anchor = None: bus origin seq = 0, missed = 3 -> [0, 2].
        s.report_lagged(None, 3);
        let outcome = s.wait_for(|_| false, Duration::from_millis(50)).await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (0, 2));
            }
            other => panic!("expected Lagged(0,2), got {other:?}"),
        }

        // Anchor = Some(0): last received was seq 0; missed = 3 -> [1, 3].
        s.report_lagged(Some(0), 3);
        let outcome = s.wait_for(|_| false, Duration::from_millis(50)).await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (1, 3));
            }
            other => panic!("expected Lagged(1,3), got {other:?}"),
        }

        // Anchor = Some(10), missed = 4 -> [11, 14].
        s.report_lagged(Some(10), 4);
        let outcome = s.wait_for(|_| false, Duration::from_millis(50)).await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                assert_eq!((from, to), (11, 14));
            }
            other => panic!("expected Lagged(11,14), got {other:?}"),
        }

        // missed = 0 is a no-op.
        s.report_lagged(Some(99), 0);
        let outcome = s.wait_for(|_| false, Duration::from_millis(50)).await;
        assert!(
            matches!(outcome, WaitOutcome::Timeout),
            "report_lagged with missed=0 must not enqueue; got {outcome:?}",
        );

        // report_lagged does not advance the stream's own cursor.
        assert_eq!(s.checkpoint(), EventCursor::Start);
        s.push(observed(4));
        assert_eq!(s.checkpoint(), EventCursor::After(4));
        match s.events_after(EventCursor::After(3)) {
            EventsAfterOutcome::Events { events, next } => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].sequence, 4);
                assert_eq!(next, EventCursor::After(4));
            }
            other => panic!("expected Events at After(3), got {other:?}"),
        }
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::Events { events, .. } => {
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].sequence, 4);
            }
            other => panic!("expected Events at Start, got {other:?}"),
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
        match s.events_after(EventCursor::Start) {
            EventsAfterOutcome::Events { events, .. } => {
                assert_eq!(events.len(), 50);
                assert_eq!(events.first().unwrap().sequence, 1);
                assert_eq!(events.last().unwrap().sequence, 50);
            }
            other => panic!("expected Events, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_wakes_parked_wait_for_with_closed() {
        let s = EventStream::new(8);
        let s2 = s.clone();
        let waiter =
            tokio::spawn(async move { s2.wait_for(|_| true, Duration::from_secs(5)).await });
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
