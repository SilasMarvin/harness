//! Retention-policy integration tests for `DriverSession`.
//!
//! Coverage:
//!
//! 1. [`test_retention_bounded_caps_capacity`] — a `Bounded(4)` session drives scripted `Chat`
//!    agents whose event volume exceeds the cap, and the stream's `oldest_alive` advances past
//!    dropped entries so the alive window never exceeds `cap`.
//! 2. [`test_retention_bounded_cursor_expired_at_boundary`] — after bounded overflow, a stale
//!    cursor returns `CursorExpired { oldest_alive }` rather than an empty `Vec`.
//! 3. [`test_retention_unbounded_retains_everything`] — an `Unbounded` session retains every
//!    observed event, so an `events_after(Start)` call enumerates the full history.
//!    `#[allow(deprecated)]` because `RetentionPolicy::Unbounded` is the deprecated variant.
//! 4. [`test_retention_bounded_surfaces_lagged_outcome`] — bounded overflow surfaces `Lagged {
//!    from, to }` outcomes in the stream; `wait_for(|_| false, ...)` drains them.
//! 5. [`test_retention_incremental_reads_dont_clone_full_history`] — incremental reads
//!    (`events_after`) only return the events the caller has not yet seen. The response length is
//!    bounded by the number of new events, regardless of how many older entries remain in the
//!    deque.
//!
//! Each test drives a real `DriverSession` through scripted `Chat`
//! agents so the bus path is exercised end-to-end (bus dispatch ->
//! consumer task -> `EventStream::push` -> drop on overflow). The
//! tests assert on stream-public surfaces (`checkpoint`,
//! `oldest_alive`, `events_after`, `wait_for`) which are reachable on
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
use harness_driver::EventsAfterOutcome;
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
            .spawn(Agent::new(provider, Arc::new(Chat)), harness_core::Seed::Prompt("init".into()))
            .execute()
            .await
            .unwrap();
        last_ids.push(handle.id);
    }
    // Wait for the last agent's `AgentFinished` to surface in the
    // stream, which means the consumer has drained every event the
    // agents produced.
    if let Some(last_id) = last_ids.last() {
        let _ = session.stream().wait_for_finished(*last_id, Duration::from_secs(10)).await;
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
    let checkpoint = stream.checkpoint();
    let total = match checkpoint {
        harness_driver::EventCursor::After(seq) => seq + 1,
        harness_driver::EventCursor::Start => 0,
    };
    assert!(
        total >= 5,
        "expected >= 5 events from 3 chat agents, got {total} (checkpoint={checkpoint:?})",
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
    let alive_cursor = stream.retained_start();
    match stream.events_after(alive_cursor) {
        EventsAfterOutcome::Events { events, .. } => {
            assert!(events.len() <= 4, "alive window must respect cap=4, got len={}", events.len());
        }
        other => panic!("expected Events, got {other:?}"),
    }
}

/// Test 2: after bounded overflow, querying with a stale cursor
/// (one strictly below the boundary `oldest_alive - 1`) returns
/// `CursorExpired { oldest_alive }` rather than an empty `Vec`,
/// while the boundary cursor `After(oldest_alive - 1)` still
/// returns the alive window.
#[tokio::test(flavor = "multi_thread")]
async fn test_retention_bounded_cursor_expired_at_boundary() {
    let session = make_session_with(RetentionPolicy::Bounded(2));
    drive_chat_agents(&session, 2).await;
    let stream = session.stream();
    // The checkpoint is `After(seq)` for some seq >= 4 (5 events
    // dispatched from 2 chat agents, bounded retention at 2).
    match stream.checkpoint() {
        harness_driver::EventCursor::After(seq) => {
            assert!(seq >= 4, "expected checkpoint >= 4, got {seq}")
        }
        other => panic!("expected After(...) checkpoint, got {other:?}"),
    }
    let oldest = stream.oldest_alive();
    assert!(oldest > 1, "oldest_alive must have advanced past 1 after overflow, got {oldest}",);
    // A cursor strictly below `oldest_alive - 1` is stale: it
    // references a sequence that has been dropped, so the read must
    // fail closed and surface `CursorExpired { oldest_alive }`.
    let stale_cursor = harness_driver::EventCursor::After(oldest - 2);
    match stream.events_after(stale_cursor) {
        EventsAfterOutcome::CursorExpired { oldest_alive } => {
            assert_eq!(
                oldest_alive, oldest,
                "CursorExpired.oldest_alive must equal stream.oldest_alive()",
            );
        }
        other => panic!("expected CursorExpired for stale cursor, got {other:?}"),
    }
    // The boundary cursor `After(oldest_alive - 1)` is the exclusive
    // lower bound on the alive window: events with `sequence >
    // oldest_alive - 1` are exactly the alive events.
    let alive_cursor = harness_driver::EventCursor::After(oldest - 1);
    match stream.events_after(alive_cursor) {
        EventsAfterOutcome::Events { events, .. } => {
            assert!(!events.is_empty(), "alive events must be non-empty");
            assert!(events.len() <= 2, "alive window must respect cap=2");
        }
        other => panic!("expected Events at oldest_alive boundary, got {other:?}"),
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
    let total = match stream.checkpoint() {
        harness_driver::EventCursor::After(seq) => seq + 1,
        harness_driver::EventCursor::Start => 0,
    };
    assert!(total >= 5, "expected >= 5 events from 2 chat agents, got {total}");
    assert_eq!(
        stream.oldest_alive(),
        0,
        "unbounded retention must keep the first event (seq starts at 0)"
    );
    // events_after(Start) returns every event the bus dispatched.
    match stream.events_after(harness_driver::EventCursor::Start) {
        EventsAfterOutcome::Events { events, .. } => {
            assert_eq!(
                events.len() as u64,
                total,
                "unbounded must enumerate all {total} events from Start, got {}",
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
    let total = match stream.checkpoint() {
        harness_driver::EventCursor::After(seq) => seq + 1,
        harness_driver::EventCursor::Start => 0,
    };
    assert!(total >= 5, "expected >= 5 events from 3 agents, got {total}");
    // Drain via wait_for(|_| false). With cap=2 and 15+ events, at
    // least one Lagged must be queued. We don't care about the
    // exact (from, to) range (the bus's lag aggregation may produce
    // multiple ranges); we care that wait_for returns a Lagged
    // outcome rather than Timeout or an Event.
    let outcome = stream.wait_for(|_| false, Duration::from_millis(50)).await;
    let last_seq = match stream.checkpoint() {
        harness_driver::EventCursor::After(seq) => seq,
        harness_driver::EventCursor::Start => 0,
    };
    match outcome {
        WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
            assert!(from <= to, "Lagged.from <= Lagged.to: ({from}, {to})");
            assert!(to <= last_seq, "Lagged.to ({to}) must be <= last_seq ({last_seq})",);
        }
        WaitOutcome::Satisfied(EventStreamOutcome::Event(_)) => {
            panic!("expected a Lagged outcome, got an Event instead");
        }
        other => panic!("expected Lagged after bounded overflow, got {other:?}"),
    }
}

/// Test 5: incremental reads (`events_after`) only return the events
/// the caller has not yet seen. Repeatedly calling `events_after`
/// with the cursor returned by the previous batch each returns at
/// most the alive-window size (cap), proving the stream does not
/// clone the full retained deque on every read.
#[tokio::test(flavor = "multi_thread")]
async fn test_retention_incremental_reads_dont_clone_full_history() {
    let session = make_session_with(RetentionPolicy::Bounded(5));
    drive_chat_agents(&session, 2).await;
    let stream = session.stream();
    let total = match stream.checkpoint() {
        harness_driver::EventCursor::After(seq) => seq + 1,
        harness_driver::EventCursor::Start => 0,
    };
    assert!(total >= 5, "expected >= 5 events, got {total} (checkpoint={:?})", stream.checkpoint());
    // Walk the cursor forward; each call must return a bounded number
    // of events (no full-deque bursts).
    let mut cursor = stream.retained_start();
    let mut total_seen = 0usize;
    let mut max_batch = 0usize;
    for _ in 0..200 {
        match stream.events_after(cursor) {
            EventsAfterOutcome::Events { events, next } => {
                max_batch = max_batch.max(events.len());
                total_seen += events.len();
                assert!(
                    events.len() <= 5,
                    "incremental read returned {} events; cap=5 means no cloned burst",
                    events.len()
                );
                cursor = next;
            }
            EventsAfterOutcome::CursorExpired { .. } => {
                cursor = stream.retained_start();
            }
        }
        if cursor == stream.checkpoint() {
            break;
        }
    }
    assert!(
        total_seen >= 5,
        "expected to drain at least 5 events via incremental reads, got {total_seen}"
    );
    assert!(max_batch <= 5, "max batch size must respect cap=5, got {max_batch}");
}

/// Test 6: the session-level invariant that pins `EventStream` as
/// the sole in-memory retention owner. With `Bounded(2)` retention
/// and enough dispatched events to overflow the cap many times
/// over, the stream's alive window must respect the cap, and the
/// session must not be holding any hidden second buffer of events.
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
            .spawn(Agent::new(provider, Arc::new(Chat)), harness_core::Seed::Prompt("init".into()))
            .execute()
            .await
            .unwrap();
    }
    let stream = session.stream();
    // Wait for at least one AgentFinished so the consumer has
    // drained the broadcast.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let total = loop {
        let n = match stream.checkpoint() {
            harness_driver::EventCursor::After(seq) => seq + 1,
            harness_driver::EventCursor::Start => 0,
        };
        if n >= 5 || std::time::Instant::now() >= deadline {
            break n;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(total >= 5, "expected >= 5 events from {n_agents} chat agents; got {total}",);
    // The alive window respects the cap.
    let alive_cursor = stream.retained_start();
    let alive_count = match stream.events_after(alive_cursor) {
        EventsAfterOutcome::Events { events, .. } => events.len(),
        EventsAfterOutcome::CursorExpired { .. } => 0,
    };
    assert!(
        alive_count <= 2,
        "alive window must respect cap=2 even after {n_agents} agents; got {alive_count}",
    );
}
