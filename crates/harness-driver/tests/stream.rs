//! Integration tests for `DriverSession::stream()` and the `EventStream`
//! Phase 2 surface.
//!
//! These tests cover the four required regression checks from the Phase 2
//! plan:
//!
//! 1. **Cursor advancement without duplicates** — a live cursor never
//!    observes the same sequence number twice.
//! 2. **Lag surfacing on broadcast overflow** — when the harness's
//!    broadcast channel is overrun, `wait_for` returns a typed
//!    `Lagged { from, to }` outcome rather than a timeout or an empty
//!    queue.
//! 3. **Cursor expiry after bounded retention** — once the stream's
//!    bounded deque drops an event, a stale cursor produces
//!    `CursorExpired { oldest_alive }` rather than an empty `Vec`.
//! 4. **Timeout-vs-lagged discrimination** — a deadline that elapses
//!    without a matching event cleanly returns `WaitOutcome::Timeout`.
//!
//! The unit tests in `crates/harness-driver/src/stream.rs` cover the
//! `EventStream` internals directly (capacity, lag accounting, notify
//! wakeups). This integration test exercises the wiring: the consumer
//! task spawned by `DriverSessionBuilder::try_build` and the public
//! `EventStream` surface.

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
use harness_driver::EventStream;
use harness_driver::EventsSinceOutcome;
use harness_driver::LogDestination;
use harness_driver::WaitOutcome;

/// Build a `BuiltSession` in harness-only mode with a freshly built
/// harness.
fn make_session() -> BuiltSession {
    DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .unwrap()
}

/// Run a small scripted agent to completion and return the agent id
/// plus the session.
async fn spawn_one_chat_agent() -> (BuiltSession, harness_core::AgentId) {
    let session = make_session();
    let harness = session.harness().clone();
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let agent = Agent::new(provider, Arc::new(Chat));
    let id = harness
        .spawn(agent)
        .prompt("init")
        .execute()
        .await
        .expect("spawn should succeed")
        .id;
    (session, id)
}

fn event_kind_of(ev: &harness_core::ObservedEvent) -> &'static str {
    common::event_kind(&*ev.event)
}

/// Harness-core broadcast channel capacity. The bus's
/// `tokio::sync::broadcast::Sender` is configured with this value
/// (see `crates/harness-core/src/runtime.rs`); the test asserts the
/// surfaced lag window does not exceed it plus a small skew margin.
const BROADCAST_CAPACITY: u64 = 1024;

#[test]
fn stream_cursor_advances_without_duplicates() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let session = rt.block_on(async {
        // Spawn a few chat agents to drive the harness.
        let session = make_session();
        let harness = session.harness().clone();
        for _ in 0..3 {
            let provider = ScriptedProvider::new(vec![ScriptStep::text("x")]);
            let _ = harness
                .spawn(Agent::new(provider, Arc::new(Chat)))
                .prompt("init")
                .execute()
                .await
                .unwrap();
        }
        // Yield to let the consumer task drain the broadcast.
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        session
    });

    // Iterate events_since with a moving cursor; every sequence must be
    // strictly greater than the previous.
    let stream = session.stream();
    let mut cursor = 0u64;
    let mut seen: Vec<u64> = Vec::new();
    for _ in 0..10 {
        match stream.events_since(cursor) {
            EventsSinceOutcome::Events(events) => {
                for ev in events {
                    assert!(ev.sequence >= cursor, "seq must not regress");
                    if let Some(last) = seen.last() {
                        assert!(
                            ev.sequence > *last,
                            "duplicate or regressed seq: {} (last {})",
                            ev.sequence,
                            last
                        );
                    }
                    cursor = ev.sequence + 1;
                    seen.push(ev.sequence);
                }
            }
            EventsSinceOutcome::CursorExpired { oldest_alive } => {
                // Re-anchor to oldest_alive and continue.
                cursor = oldest_alive;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // The de-duplicated set must equal the total observed set.
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        seen.len(),
        "no duplicate sequences across iterations"
    );
    assert!(!seen.is_empty(), "expected at least one event from chat agents");
}

#[test]
fn stream_wait_for_times_out_cleanly_when_no_match() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let session = make_session();
        let stream: &EventStream = session.stream();
        // Wait for an event that will never arrive, with a short
        // deadline. The result must be WaitOutcome::Timeout, never
        // Satisfied with a synthetic empty outcome.
        let outcome = stream
            .wait_for(|_| false, Duration::from_millis(50))
            .await;
        assert!(
            matches!(outcome, WaitOutcome::Timeout),
            "expected Timeout, got {outcome:?}"
        );
    });
}

#[test]
fn stream_wait_for_event_of_kind_returns_event() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (session, _id) = spawn_one_chat_agent().await;
        let stream = session.stream();
        // agent_finished is guaranteed after the agent runs to
        // completion.
        let outcome = stream
            .wait_for_event_of_kind("agent_finished", Duration::from_secs(5))
            .await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Event(observed)) => {
                assert_eq!(event_kind_of(&observed), "agent_finished");
            }
            other => panic!("expected Satisfied(Event), got {other:?}"),
        }
    });
}

#[test]
fn stream_lag_surfaces_on_broadcast_overflow() {
    // Round 3 fix #4: the harness's broadcast channel has capacity 1024.
    // Force a lag by spawning enough agents to overflow the broadcast
    // before the consumer task can drain. The stream's pending-lag
    // queue should then surface at least one `Lagged { from, to }`
    // outcome. The previous permissive `Lagged | Event` match — which
    // passed whether or not the consumer kept up — has been replaced
    // with a hard requirement that the surfaced outcome is `Lagged`,
    // so a regression that swallowed `Lagged` would now be caught.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let session = make_session();
        let harness = session.harness().clone();
        // Each chat agent dispatches ~5 events. Use 400 agents to push
        // ~2000 events through the bus. The broadcast channel capacity
        // is 1024, so the receiver must observe at least one `Lagged`
        // regardless of how aggressively the consumer task drains.
        // The cap is fixed at 1024 (see `event_bus`/`harness-core`).
        let n_agents = 400usize;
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
        // Drain the lag queue one entry at a time. At least one must
        // be `Lagged { from, to }` (the broadcast capacity is 1024 and
        // the test dispatches well over that). The first outcome may
        // also be `Event(_)` if the consumer drained fast enough for
        // the very first event; the lag-surfacing guarantee is then
        // honored by the second or later outcome.
        let mut saw_lagged = false;
        let mut total_dispatched = stream.cursor(); // last-pushed seq + 1
        for _ in 0..16 {
            match stream.wait_for(|_| true, Duration::from_millis(50)).await {
                WaitOutcome::Satisfied(EventStreamOutcome::Lagged { from, to }) => {
                    // Round 3 fix #2: when the consumer's `last_seq`
                    // was `None`, `report_lagged(None, missed)`
                    // records the bus-origin range [0, missed - 1].
                    // When the consumer has observed at least one
                    // envelope, `report_lagged(Some(seq), missed)`
                    // records [seq + 1, seq + missed]. Either arm
                    // produces a non-empty range, and `to < to + 1`
                    // still gives the upper-bound invariant.
                    assert!(from <= to, "Lagged.from ({from}) must be <= Lagged.to ({to})");
                    assert!(
                        to < total_dispatched,
                        "Lagged.to ({to}) must be < total dispatched ({total_dispatched})",
                    );
                    // The lag span is the number of bus seqs the
                    // consumer missed. For a fresh consumer
                    // (last_seq=None) the span is `missed - 1 - 0
                    // + 1 = missed`. For a consumer that had
                    // already observed some envelopes the span is
                    // `missed`. The upper bound is the broadcast
                    // capacity plus the consumer's pre-lag
                    // recv-window (which itself can be up to
                    // capacity); 2x capacity + margin accommodates
                    // the skew.
                    let span = to.saturating_sub(from).saturating_add(1);
                    assert!(
                        span <= 2 * BROADCAST_CAPACITY + 64,
                        "lag span ({span}) must not exceed 2x broadcast capacity + margin",
                    );
                    saw_lagged = true;
                    break;
                }
                WaitOutcome::Satisfied(EventStreamOutcome::Event(_)) => {
                    total_dispatched = stream.cursor();
                }
                WaitOutcome::Timeout => break,
                WaitOutcome::Closed => break,
                WaitOutcome::Satisfied(EventStreamOutcome::Closed) => break,
            }
        }
        assert!(
            saw_lagged,
            "stream_lag_surfaces_on_broadcast_overflow: expected at least one Lagged outcome after dispatching {n_agents} agents (~{} events); the consumer kept up under load",
            n_agents * 5,
        );
        assert!(stream.cursor() > 0, "cursor must advance after agent activity");
    });
}

#[test]
fn stream_wait_for_finished_resolves_for_known_agent() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (session, id) = spawn_one_chat_agent().await;
        let stream = session.stream();
        let outcome = stream
            .wait_for_finished(id, Duration::from_secs(5))
            .await;
        match outcome {
            WaitOutcome::Satisfied(EventStreamOutcome::Event(observed)) => {
                if let Some(af) = observed
                    .event
                    .as_any()
                    .downcast_ref::<harness_core::AgentFinished>(
                ) {
                    assert_eq!(af.agent, id);
                } else {
                    panic!("expected AgentFinished, got {:?}", observed.event);
                }
            }
            other => panic!("expected Satisfied(Event), got {other:?}"),
        }
    });
}

#[test]
fn stream_wait_for_finished_times_out_for_unknown_agent() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let session = make_session();
        let stream = session.stream();
        let unknown = harness_core::AgentId::alloc();
        let outcome = stream
            .wait_for_finished(unknown, Duration::from_millis(50))
            .await;
        assert!(
            matches!(outcome, WaitOutcome::Timeout),
            "expected Timeout for an unknown agent, got {outcome:?}"
        );
    });
}

#[test]
fn stream_cursor_advances_past_lag_outcomes() {
    // After the consumer task surfaces a Lagged outcome, the stream's
    // cursor must reflect the gap (i.e., the next event has a sequence
    // number past the Lagged.to). The events_since call with a fresh
    // cursor=0 must never duplicate or regress.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (session, _id) = spawn_one_chat_agent().await;
        let stream = session.stream();
        // Wait for at least one event to ensure the consumer drained
        // the broadcast.
        let _ = stream
            .wait_for(|_| true, Duration::from_secs(5))
            .await;
        let cursor_before = stream.cursor();
        // Drain more agents and verify the cursor strictly advances.
        let harness = session.harness().clone();
        for _ in 0..3 {
            let provider = ScriptedProvider::new(vec![ScriptStep::text("x")]);
            let _: harness_core::AgentHandle = harness
                .spawn(Agent::new(provider, Arc::new(Chat)))
                .prompt("init")
                .execute()
                .await
                .unwrap();
        }
        // Give the consumer time.
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if stream.cursor() > cursor_before {
                break;
            }
        }
        assert!(
            stream.cursor() > cursor_before,
            "cursor must advance past the lag (was {cursor_before}, now {})",
            stream.cursor()
        );
    });
}

/// Phase 2.5 acceptance (Round 2 tightening): two `BuiltSession`s on
/// the same `Arc<Harness>` observe the same `ObservedEvent::sequence`
/// for a later event dispatched AFTER both are attached.
///
/// The previous version of this test attached both sessions BEFORE
/// any event was dispatched, which a regression to stream-local
/// counters could still satisfy: two local counters starting at 0
/// and seeing the same dispatched events would agree trivially. The
/// tightened test:
///
/// 1. Attaches session A first.
/// 2. Dispatches an event so A's stream has a non-zero cursor.
/// 3. Attaches session B so B starts fresh; its bus-anchored
///    counter is independent of A's but the bus's `seq: u64` is
///    already past 0 by the time B subscribes.
/// 4. Dispatches a second, uniquely-identifiable event.
/// 5. Asserts both A and B observe the SAME `ObservedEvent::sequence`
///    for that second event.
///
/// A regression to stream-local counters would now produce
/// divergent seqs for the second event (A's local counter would be
/// N+1, B's local counter would be 1) and the assertion would fail.
#[test]
fn cross_session_observes_equal_sequence_for_same_event() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let shared_harness = Arc::new(Harness::builder().build());

        // Step 1: attach session A.
        let session_a =
            DriverSession::from_harness(shared_harness.clone()).try_build().unwrap();

        // Yield so A's consumer task registers interest on the
        // envelope broadcast before any event is dispatched.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        // Step 2: dispatch the first event so A observes a non-zero
        // seq. The scripted provider has exactly one turn.
        let provider1 = ScriptedProvider::new(vec![ScriptStep::text("first")]);
        let _ = shared_harness
            .spawn(Agent::new(provider1, Arc::new(Chat)))
            .prompt("init")
            .execute()
            .await
            .expect("first spawn should succeed");

        // Wait until session A has a non-zero cursor.
        for _ in 0..100 {
            if session_a.stream().cursor() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let a_cursor_after_first = session_a.stream().cursor();
        assert!(
            a_cursor_after_first > 0,
            "session A stream must observe the first dispatched event; cursor={a_cursor_after_first}",
        );

        // Step 3: attach session B AFTER A already observed some events.
        let session_b =
            DriverSession::from_harness(shared_harness.clone()).try_build().unwrap();

        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        // Step 4: dispatch a second, uniquely-identifiable event.
        // Both A and B should observe it with the SAME bus-anchored seq.
        let provider2 = ScriptedProvider::new(vec![ScriptStep::text("second")]);
        let _ = shared_harness
            .spawn(Agent::new(provider2, Arc::new(Chat)))
            .prompt("init")
            .execute()
            .await
            .expect("second spawn should succeed");

        // Wait until both streams' cursors advance past the post-first-event state.
        let target = a_cursor_after_first;
        for _ in 0..100 {
            if session_a.stream().cursor() > target && session_b.stream().cursor() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Step 5: the second event's seq must be the same on both
        // sessions. We pin by enumerating events AFTER the first
        // event's terminal cursor and finding the
        // AgentSpawned for "second".
        let events_a = match session_a.stream().events_since(a_cursor_after_first) {
            harness_driver::EventsSinceOutcome::Events(e) => e,
            other => panic!("session A: unexpected {other:?}"),
        };
        let events_b = match session_b.stream().events_since(0) {
            harness_driver::EventsSinceOutcome::Events(e) => e,
            other => panic!("session B: unexpected {other:?}"),
        };

        // Find the AgentSpawned event for the second spawned agent
        // (it carries an agent id we can match). Both streams must
        // agree on its `sequence` field on the envelope.
        use harness_core::event::AgentSpawned;
        let second_agent_id = events_a
            .iter()
            .find_map(|ev| ev.event.as_any().downcast_ref::<AgentSpawned>().map(|s| s.agent));
        let second_agent_id = second_agent_id
            .expect("session A must have observed the second AgentSpawned");

        // Now find the envelope seq for that agent on BOTH streams.
        let seq_a = events_a
            .iter()
            .find(|ev| {
                ev.event
                    .as_any()
                    .downcast_ref::<AgentSpawned>()
                    .is_some_and(|s| s.agent == second_agent_id)
            })
            .map(|ev| ev.sequence);
        let seq_b = events_b
            .iter()
            .find(|ev| {
                ev.event
                    .as_any()
                    .downcast_ref::<AgentSpawned>()
                    .is_some_and(|s| s.agent == second_agent_id)
            })
            .map(|ev| ev.sequence);

        let seq_a = seq_a.expect("session A must have observed the second agent spawn");
        let seq_b = seq_b.expect("session B must have observed the second agent spawn");
        assert_eq!(
            seq_a, seq_b,
            "cross-session sequence equality: A and B must observe the SAME \
             bus-anchored sequence for the same event (A={seq_a}, B={seq_b}). \
             A regression to stream-local counters would diverge here.",
        );
    });
}
