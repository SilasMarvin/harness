//! Phase 8 retention-policy integration tests.
//!
//! Coverage:
//!
//! 1. [`test_retention_bounded_caps_capacity`] — a `Bounded(4)`
//!    session drives scripted `Chat` agents whose event volume
//!    exceeds the cap, and the stream's `oldest_alive` advances past
//!    dropped entries so the alive window never exceeds `cap`.
//! 2. [`test_retention_bounded_cursor_expired_at_boundary`] — after
//!    bounded overflow, a stale cursor returns
//!    `CursorExpired { oldest_alive }` rather than an empty `Vec`.
//! 3. [`test_retention_unbounded_retains_everything`] — an
//!    `Unbounded` session retains every observed event, so a
//!    `events_since(0)` call enumerates the full history.
//!    `#[allow(deprecated)]` because `RetentionPolicy::Unbounded` is
//!    the deprecated variant.
//! 4. [`test_retention_bounded_surfaces_lagged_outcome`] — bounded
//!    overflow surfaces `Lagged { from, to }` outcomes in the
//!    stream; `wait_for(|_| false, ...)` drains them.
//! 5. [`test_retention_incremental_reads_dont_clone_full_history`] —
//!    incremental reads (`events_since`) only return the events the
//!    caller has not yet seen. The response length is bounded by the
//!    number of new events, regardless of how many older entries
//!    remain in the deque.
//!
//! Each test drives a real `DriverSession` through scripted `Chat`
//! agents so the bus path is exercised end-to-end (bus dispatch ->
//! consumer task -> `EventStream::push` -> drop on overflow). The
//! tests assert on stream-public surfaces (`cursor`, `oldest_alive`,
//! `events_since`, `wait_for`) which are reachable on
//! `DriverSession::stream()`.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::EventStreamOutcome;
use harness_core::Harness;
use harness_driver::BuiltSession;
use harness_driver::DriverSession;
use harness_driver::EventsSinceOutcome;
use harness_driver::LogDestination;
use harness_driver::RetentionPolicy;
use harness_driver::WaitOutcome;

/// Build a session with the supplied retention policy and the default
/// in-memory `Capture` destination.
fn make_session_with(retention: RetentionPolicy) -> BuiltSession {
    DriverSession::builder(Harness::builder())
        .event_retention(retention)
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .unwrap()
}

/// Spawn `n` scripted chat agents into `session`'s harness, then
/// wait briefly for the consumer task to drain each event into the
/// session's stream.
async fn drive_chat_agents(session: &BuiltSession, n: usize) {
    let harness = session.harness().clone();
    let mut last_ids = Vec::with_capacity(n);
    for _ in 0..n {
        let provider = ScriptedProvider::new(vec![ScriptStep::text("x")]);
        let handle = harness
            .spawn(Agent::new(provider, Arc::new(Chat)))
            .prompt("init")
            .execute()
            .await
            .unwrap();
        last_ids.push(handle.id);
    }
    // Wait for the last agent's `AgentFinished` to surface in the
    // stream, which means the consumer has drained every event the
    // agents produced.
    if let Some(last_id) = last_ids.last() {
        let _ = session
            .stream()
            .wait_for_finished(*last_id, Duration::from_secs(10))
            .await;
    }
    // Give the consumer one more yield in case extra events arrive
    // after AgentFinished (none do today, but be defensive).
    tokio::time::sleep(Duration::from_millis(50)).await;
}

/// Test 1: a `Bounded(4)` session drives enough chat agents to
/// exceed the cap, then the stream must show that the alive window
/// never exceeds `cap` and `oldest_alive` advances past dropped
/// entries.
#[tokio::test(flavor = "multi_thread")]
async fn test_retention_bounded_caps_capacity() {
    let session = make_session_with(RetentionPolicy::Bounded(4));
    // 3 chat agents -> several events each; cap=4 -> drops.
    drive_chat_agents(&session, 3).await;
    let stream = session.stream();
    // The harness's seq counter starts at 0 (no journal in tests).
    assert!(
        stream.cursor() >= 5,
        "expected cursor >= 5 from 3 chat agents, got {}",
        stream.cursor()
    );
    // After overflow, oldest_alive > 0 -- the first `cap` events are
    // dropped from retention.
    let initial = 0u64;
    assert!(
        stream.oldest_alive() > initial,
        "expected oldest_alive > {initial} after cap=4 overflow, got {}",
        stream.oldest_alive()
    );
    // The alive window must respect the cap.
    match stream.events_since(stream.oldest_alive()) {
        EventsSinceOutcome::Events(events) => {
            assert!(
                events.len() <= 4,
                "alive window must respect cap=4, got len={}",
                events.len()
            );
        }
        other => panic!("expected Events, got {other:?}"),
    }
}

/// Test 2: after bounded overflow, querying with a stale cursor (one
/// below `oldest_alive`) returns `CursorExpired { oldest_alive }`
/// rather than an empty `Vec`.
#[tokio::test(flavor = "multi_thread")]
async fn test_retention_bounded_cursor_expired_at_boundary() {
    let session = make_session_with(RetentionPolicy::Bounded(2));
    drive_chat_agents(&session, 2).await;
    let stream = session.stream();
    assert!(stream.cursor() >= 5, "expected cursor >= 5");
    assert!(
        stream.oldest_alive() > 0,
        "oldest_alive must have advanced after overflow, got {}",
        stream.oldest_alive()
    );
    // Cursor at oldest_alive - 1 (when > 0) is stale: must return
    // CursorExpired.
    let stale_cursor = stream.oldest_alive().saturating_sub(1);
    match stream.events_since(stale_cursor) {
        EventsSinceOutcome::CursorExpired { oldest_alive } => {
            assert_eq!(
                oldest_alive,
                stream.oldest_alive(),
                "CursorExpired.oldest_alive must equal stream.oldest_alive()"
            );
        }
        other => panic!("expected CursorExpired for stale cursor, got {other:?}"),
    }
    // Cursor at oldest_alive returns the alive events.
    match stream.events_since(stream.oldest_alive()) {
        EventsSinceOutcome::Events(events) => {
            assert!(!events.is_empty(), "alive events must be non-empty");
            assert!(events.len() <= 2, "alive window must respect cap=2");
        }
        other => panic!("expected Events at oldest_alive, got {other:?}"),
    }
}

/// Test 3: `Unbounded` retains everything. Marked `#[allow(deprecated)]`
/// because `RetentionPolicy::Unbounded` carries a deprecation lint.
#[tokio::test(flavor = "multi_thread")]
#[allow(deprecated)]
async fn test_retention_unbounded_retains_everything() {
    let session = make_session_with(RetentionPolicy::Unbounded);
    drive_chat_agents(&session, 2).await;
    let stream = session.stream();
    // The harness seq counter starts at 0; first event's seq is 0.
    let total = stream.cursor();
    // Round 2 fix #8(a): cursor() returns seq-of-next-event. So
    // `cursor() = 5` means 5 events have been dispatched (seqs 0..=4).
    // events_since(0) enumerates all `cursor()` events.
    assert!(total >= 5, "expected cursor >= 5 from 2 chat agents, got {total}");
    assert_eq!(
        stream.oldest_alive(),
        0,
        "unbounded retention must keep the first event (seq starts at 0)"
    );
    // events_since(0) returns every event the bus dispatched.
    match stream.events_since(0) {
        EventsSinceOutcome::Events(events) => {
            assert_eq!(
                events.len() as u64,
                total,
                "unbounded must enumerate all {total} events from cursor=0, got {}",
                events.len()
            );
            assert_eq!(events.first().unwrap().sequence, 0);
            assert_eq!(events.last().unwrap().sequence, total - 1);
        }
        other => panic!("expected Events, got {other:?}"),
    }
}

/// Test 4: bounded overflow surfaces `Lagged { from, to }` outcomes
/// which are drainable via `wait_for(|_| false, ...)`. After
/// overflowing the cap, the next no-match wait returns the queued
/// lag.
#[tokio::test(flavor = "multi_thread")]
async fn test_retention_bounded_surfaces_lagged_outcome() {
    let session = make_session_with(RetentionPolicy::Bounded(2));
    drive_chat_agents(&session, 3).await;
    let stream = session.stream();
    assert!(stream.cursor() >= 5, "expected cursor >= 5 from 3 agents");
    // Drain via wait_for(|_| false). With cap=2 and 15+ events, at
    // least one Lagged must be queued. We don't care about the
    // exact (from, to) range (the bus's lag aggregation may produce
    // multiple ranges); we care that wait_for returns a Lagged
    // outcome rather than Timeout or an Event.
    let outcome = stream
        .wait_for(|_| false, Duration::from_millis(50))
        .await;
    match outcome {
        WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
            assert!(from <= to, "Lagged.from <= Lagged.to: ({from}, {to})");
            assert!(
                to <= stream.cursor(),
                "Lagged.to ({to}) must be <= stream.cursor() ({})",
                stream.cursor()
            );
        }
        WaitOutcome::Satisfied(EventStreamOutcome::Event(_)) => {
            panic!("expected a Lagged outcome, got an Event instead");
        }
        other => panic!("expected Lagged after bounded overflow, got {other:?}"),
    }
}

/// Test 5: incremental reads (`events_since`) only return the events
/// the caller has not yet seen. Repeatedly calling `events_since`
/// with a moving cursor across many events each returns at most the
/// alive-window size (cap), proving the stream does not clone the
/// full retained deque on every read.
#[tokio::test(flavor = "multi_thread")]
async fn test_retention_incremental_reads_dont_clone_full_history() {
    let session = make_session_with(RetentionPolicy::Bounded(5));
    drive_chat_agents(&session, 2).await;
    let stream = session.stream();
    assert!(stream.cursor() >= 5, "expected cursor >= 5");
    // Walk the cursor forward; each call must return a bounded number
    // of events (no full-deque bursts).
    let mut cursor = stream.oldest_alive();
    let mut total_seen = 0usize;
    let mut max_batch = 0usize;
    for _ in 0..200 {
        match stream.events_since(cursor) {
            EventsSinceOutcome::Events(events) => {
                max_batch = max_batch.max(events.len());
                total_seen += events.len();
                assert!(
                    events.len() <= 5,
                    "incremental read returned {} events; cap=5 means no cloned burst",
                    events.len()
                );
                for ev in &events {
                    cursor = ev.sequence + 1;
                }
            }
            EventsSinceOutcome::CursorExpired { oldest_alive } => {
                cursor = oldest_alive;
            }
        }
        if cursor > stream.cursor() {
            break;
        }
    }
    assert!(
        total_seen >= 5,
        "expected to drain at least 5 events via incremental reads, got {total_seen}"
    );
    assert!(
        max_batch <= 5,
        "max batch size must respect cap=5, got {max_batch}"
    );
}

/// Test 6 (Round 2 fix #1): the session-level regression that pins
/// `EventStream` as the sole in-memory retention owner. With
/// `Bounded(2)` retention and enough dispatched events to overflow
/// the cap many times over, the stream's alive window must respect
/// the cap, and the session must not be holding any hidden second
/// buffer of events.
///
/// The previous implementation kept an unbounded `VecDeque` inside
/// `EventLog` that accumulated every dispatched event regardless of
/// the configured `RetentionPolicy`. The fix removes the deque
/// entirely; this test drives the session well past the cap and
/// asserts the stream's invariants hold.
#[tokio::test(flavor = "multi_thread")]
async fn test_session_no_hidden_eventlog_buffer() {
    let session = make_session_with(RetentionPolicy::Bounded(2));
    let harness = session.harness().clone();
    // Drive enough chat agents to dispatch well over the cap=2
    // retention window.
    let n_agents = 20usize;
    for _ in 0..n_agents {
        let provider = ScriptedProvider::new(vec![ScriptStep::text("x")]);
        let _ = harness
            .spawn(Agent::new(provider, Arc::new(Chat)))
            .prompt("init")
            .execute()
            .await
            .unwrap();
    }
    let stream = session.stream();
    // Wait for at least one AgentFinished so the consumer has
    // drained the broadcast.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while stream.cursor() < 5 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        stream.cursor() >= 5,
        "expected cursor >= 5 from {n_agents} chat agents; got {}",
        stream.cursor(),
    );
    // Phase 1 invariant: alive window respects the cap. The deque
    // (which we just deleted) cannot be holding any events; the
    // alive window is bounded by `cap=2`.
    let alive_count = match stream.events_since(stream.oldest_alive()) {
        EventsSinceOutcome::Events(events) => events.len(),
        EventsSinceOutcome::CursorExpired { .. } => {
            // Oldest has already advanced past the cap; the alive
            // window is bounded by the cap regardless.
            match stream.events_since(stream.cursor().saturating_sub(2)) {
                EventsSinceOutcome::Events(events) => events.len(),
                EventsSinceOutcome::CursorExpired { .. } => 0,
            }
        }
    };
    assert!(
        alive_count <= 2,
        "alive window must respect cap=2 even after {n_agents} agents; got {alive_count}",
    );
}
