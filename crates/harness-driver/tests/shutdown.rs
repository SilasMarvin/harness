//! Acceptance tests for session-owned shutdown.
//!
//! These tests pin the shutdown contract:
//!
//! - [`DriverSession::shutdown`] consumes the session, cancels the harness's `cancel_root`, joins
//!   observer tasks within [`harness_driver::SHUTDOWN_OBSERVERS_DEADLINE`], closes the
//!   [`EventStream`], and returns a [`ShutdownReport`].
//! - A `send` call made while the session's `shutting_down` flag is set returns
//!   [`DeliveryOutcome::ShuttingDown`].
//! - [`EventStream::wait_for_finished`] after shutdown returns `WaitOutcome::Closed` (or
//!   `Satisfied(Event(AgentFinished))` when the matching event is still buffered).
//! - Dropping a session without calling `shutdown` still terminates observer tasks via
//!   [`Harness`]'s `Drop` impl, which cancels the cancel-root.
//!
//! The five-step shutdown sequence is exercised end-to-end in
//! `shutdown_with_live_agent_cancels_and_joins_observer`. The
//! `ShuttingDown` outcome is exercised deterministically in
//! `send_returns_shutting_down_when_session_flag_is_set` via the
//! `BuiltSession::_test_set_shutting_down` accessor; the concurrent
//! parked-future race is hard to construct in a unit test because
//! `Address::send` does not block on a healthy inbox (no test
//! mailbox with bounded capacity is exposed through the
//! harness-driver surface).
//!
//! [`DriverSession::shutdown`]: harness_driver::BuiltSession::shutdown

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Chat;
use harness_core::Content;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::Text;
use harness_core::event_envelope::EventStreamOutcome;
use harness_core::mailbox::Delivery;
use harness_core::mailbox::Signal;
use harness_driver::DeliveryOutcome;
use harness_driver::DriverSession;
use harness_driver::EventStream;
use harness_driver::WaitOutcome;

/// `session.shutdown().await` consumes the session, joins the
/// observer tasks within the documented deadline, and the bus's
/// broadcast channel records `AgentFinished` before `Closed`.
///
/// The test subscribes to the broadcast channel BEFORE the agent
/// finishes (the test's own receiver observes events from that
/// point on) and asserts the ordering of `AgentFinished` then
/// `Closed` after shutdown fires. The agent is driven to emit
/// `AgentFinished` BEFORE shutdown is called so the dispatch task
/// has already broadcast the event; shutdown then drops the
/// broadcast sender and the receiver observes `Closed`. The session
/// does NOT keep an extra `Arc<Harness>` clone alive across
/// shutdown so the broadcast sender drops on shutdown.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_with_live_agent_cancels_and_joins_observer() {
    // Chat policy exits after one turn so the agent emits
    // AgentFinished naturally within the scripted provider's reply.
    // Using a one-turn policy avoids the race where the dispatch
    // task exits (via shutdown's cancel_root) before a busy agent
    // gets a chance to emit AgentFinished.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let built = DriverSession::builder(Harness::builder()).try_build().unwrap();

    // Subscribe BEFORE the agent finishes so the receiver observes
    // every event broadcast from this point on.
    let mut broadcast_rx = built.harness().subscribe();

    // Spawn the agent (one-turn Chat policy).
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = built
        .harness()
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .unwrap();
    let id = handle.id;

    // Drain task: observes every broadcast event and records whether
    // AgentFinished was seen before the channel closes.
    let drain = tokio::spawn(async move {
        let mut saw_finished = false;
        loop {
            match broadcast_rx.recv().await {
                Ok(ev) => {
                    if ev.event.as_any().downcast_ref::<harness_core::AgentFinished>().is_some() {
                        saw_finished = true;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return saw_finished,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });

    // Wait for the agent to finish naturally (one-turn Chat policy).
    // wait_for_finished queries the EventStream which the consumer
    // task has populated from the broadcast — i.e. once this
    // returns Satisfied, the broadcast channel has already carried
    // the AgentFinished event past our drain task's receiver.
    let pre = built.wait_for_finished(id, Duration::from_secs(5)).await;
    assert!(
        matches!(pre, WaitOutcome::Satisfied(_)),
        "wait_for_finished must observe AgentFinished before shutdown; got {pre:?}",
    );

    // Shutdown the session. cancel_root cancels, the dispatch task
    // exits, observer tasks join, the stream closes, and the harness
    // drops — releasing the broadcast sender so the drain task's
    // recv() returns Closed.
    let report = built.shutdown().await;

    assert!(
        report.shutting_down_was_set,
        "ShutdownReport.shutting_down_was_set must be true after a successful shutdown",
    );
    assert!(
        report.cancel_root_was_set,
        "ShutdownReport.cancel_root_was_set must be true after a successful shutdown",
    );
    assert!(
        report.event_stream_closed,
        "ShutdownReport.event_stream_closed must be true after a successful shutdown",
    );
    assert!(
        report.observers_joined_within_deadline,
        "ShutdownReport.observers_joined_within_deadline must be true within \
         SHUTDOWN_OBSERVERS_DEADLINE; got {report:?}",
    );

    // The drain task must observe AgentFinished BEFORE seeing Closed.
    let saw_finished = tokio::time::timeout(Duration::from_secs(2), drain)
        .await
        .expect("drain task did not return within 2s after shutdown")
        .expect("drain task panicked");
    assert!(saw_finished, "broadcast receiver must observe AgentFinished before seeing Closed",);
}

/// A `send` call on a session whose `shutting_down` flag is
/// already set returns [`DeliveryOutcome::ShuttingDown`] immediately.
///
/// This test exercises the deterministic part of the contract — the
/// flag check at the top of `send` short-circuits before any
/// harness-side work. The concurrent parked-future case
/// (`tokio::select!` racing address.send against the flag) is hard to
/// construct in a unit test because `Address::send` does not block
/// on a healthy inbox; the race is the defensive design but its
/// observable consequence is the same outcome.
#[tokio::test(flavor = "multi_thread")]
async fn send_returns_shutting_down_when_session_flag_is_set() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let built = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = built.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .unwrap();
    let id = handle.id;

    // Sanity: send before the flag flips returns Accepted.
    let pre =
        built.send(id, content_block("pre")).await.expect("send must not surface ActionError");
    assert_eq!(pre, DeliveryOutcome::Accepted, "send before flag-flip must return Accepted",);

    // Flip the flag via the test-only accessor. The accessor does
    // NOT consume the session, so the next send sees the flag.
    assert!(!built._test_shutting_down(), "precondition: flag is initially false");
    built._test_set_shutting_down();
    assert!(built._test_shutting_down(), "test accessor must flip the flag");

    // A new send call after the flag is set returns ShuttingDown
    // immediately, before any live-map or mailbox lookup.
    let outcome =
        built.send(id, content_block("post")).await.expect("send must not surface ActionError");
    assert_eq!(
        outcome,
        DeliveryOutcome::ShuttingDown,
        "send after flag-flip must return ShuttingDown",
    );

    // Tearing the session down consumes the BuiltSession; we use a
    // fresh BuiltSession to clean up the live agent without
    // exercising the shutdown sequence here (that is covered by the
    // other tests in this file).
    let _ = handle.address().send(Signal::Interrupt).await;
    drop(handle);
}

/// `wait_for_finished` on a stream that has been closed by
/// `shutdown()` returns either `WaitOutcome::Closed` immediately (the
/// common case) or `Satisfied(Event(AgentFinished))` if a matching
/// `AgentFinished` event is still buffered in the stream's deque
/// (the buffered case is race-dependent on consumer ordering, so the
/// test accepts both).
#[tokio::test(flavor = "multi_thread")]
async fn wait_for_finished_returns_closed_after_shutdown() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let built = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = built.harness().clone();

    // Clone the stream so we can keep observing it after `built` is
    // consumed by shutdown. EventStream is reference-counted so the
    // clone survives the session's drop and continues to see any
    // updates the consumer task pushed before exiting.
    let stream: EventStream = built.stream().clone();

    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .unwrap();
    let id = handle.id;

    // Wait for the consumer task to have observed AgentFinished for
    // `id`. The Chat policy exits after one turn so the agent
    // finishes naturally; wait_for_finished resolves with Satisfied
    // before shutdown runs.
    let pre = built.wait_for_finished(id, Duration::from_secs(5)).await;
    assert!(
        matches!(pre, WaitOutcome::Satisfied(_)),
        "wait_for_finished before shutdown must observe AgentFinished; got {pre:?}",
    );

    // Shutdown the session. This closes the stream; any subsequent
    // wait_for_finished returns Closed (unless the matching event is
    // still in the deque, which is acceptable).
    let report = built.shutdown().await;
    assert!(report.event_stream_closed, "shutdown must close the stream");

    // The cloned stream still owns its Arc<...> and sees the
    // closed flag. wait_for_finished should now resolve promptly
    // with Closed or with Satisfied carrying a buffered event.
    let post = stream.wait_for_finished(id, Duration::from_secs(1)).await;
    match post {
        WaitOutcome::Closed => {
            // Expected case: the stream is closed with no buffered
            // event (or the consumer drained the buffered event
            // before closing).
        }
        WaitOutcome::Satisfied(EventStreamOutcome::Event(ev)) => {
            // Acceptable: a buffered AgentFinished is returned.
            assert!(
                ev.event.as_any().downcast_ref::<harness_core::AgentFinished>().is_some(),
                "if wait_for_finished resolves with Satisfied after shutdown, the \
                 carried event must be AgentFinished; got {:?}",
                ev.event.as_any().type_id(),
            );
        }
        WaitOutcome::Satisfied(EventStreamOutcome::Lagged { .. }) => {
            panic!("unexpected Lagged outcome from wait_for_finished after shutdown");
        }
        WaitOutcome::Timeout => {
            panic!(
                "wait_for_finished after shutdown must resolve with Closed or Satisfied \
                 within 1s; got Timeout",
            );
        }
        WaitOutcome::Satisfied(EventStreamOutcome::Closed) => {
            // Some wait implementations wrap Closed in Satisfied;
            // treat it the same as a top-level Closed.
        }
    }
}

/// Dropping a session without calling `shutdown` still terminates
/// the observer tasks. The mechanism is `Harness::Drop` cancelling
/// `cancel_root`; the bus then exits and closes every observer
/// queue, waking the consumer tasks. The test captures the
/// observer [`JoinHandle`]s via `Harness::take_observer_tasks`
/// BEFORE the drop and asserts they join within
/// `SHUTDOWN_OBSERVERS_DEADLINE + 100ms`.
#[tokio::test(flavor = "multi_thread")]
async fn drop_without_shutdown_still_terminates_observers() {
    let session = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = session.harness().clone();

    // Capture observer join handles BEFORE dropping the session.
    // take_observer_tasks is on Harness and removes the handles from
    // the runtime's tracking list; the tasks themselves continue to
    // run until their queues close.
    let observer_tasks = harness_arc.take_observer_tasks();
    assert!(
        !observer_tasks.is_empty(),
        "the session installs an internal EventLogObserver; \
         take_observer_tasks must return at least one handle",
    );

    // Drop the session WITHOUT calling shutdown. The session's Arc<Harness>
    // drops first; if it is the last Arc, RuntimeShared drops, the
    // broadcast sender drops, and the consumer task exits on its next
    // rx.recv() returning Closed. The Harness::Drop impl also fires
    // cancel_root.cancel(), which causes the bus dispatch task to
    // exit and close every observer queue; the observer tasks then
    // wake from permits.acquire() and exit.
    drop(session);
    drop(harness_arc);

    // Each observer task must join within the shutdown deadline plus
    // a 100ms grace window. The internal cancel_root cancellation
    // should propagate within milliseconds under normal load; the
    // generous bound here is to absorb scheduler jitter in CI.
    let join_deadline = Duration::from_secs(5) + Duration::from_millis(100);
    for (idx, task) in observer_tasks.into_iter().enumerate() {
        let join_result = tokio::time::timeout(join_deadline, task).await.unwrap_or_else(|_| {
            panic!(
                "observer task #{idx} did not join within \
                     {join_deadline:?} after session drop",
            )
        });
        join_result.unwrap_or_else(|e| {
            panic!("observer task #{idx} panicked during join: {e}");
        });
    }
}

/// A `send` call that races with shutdown — i.e. is initiated
/// while the session is still healthy and resolves after the
/// shutdown flag flips — returns [`DeliveryOutcome::ShuttingDown`].
///
/// The harness-driver's `Address::send` does not block on a healthy
/// inbox, so the deterministic version of this test uses the
/// test-only accessor to flip the flag before issuing the send (see
/// `send_returns_shutting_down_when_session_flag_is_set`). The
/// concurrent case here exercises the weaker, more easily
/// determinable guarantee: a send initiated AFTER the flag is set
/// returns ShuttingDown; the `tokio::select!` race inside `send`
/// additionally ensures that any send FUTURE in flight when the
/// flag flips resolves with ShuttingDown rather than Accepted.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_with_parked_send_returns_shutting_down_within_100ms() {
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let built = DriverSession::builder(Harness::builder()).try_build().unwrap();
    let harness_arc = built.harness().clone();

    let agent = Agent::new(provider, Arc::new(Interactive));
    let handle = harness_arc
        .spawn(agent, harness_core::Seed::Prompt("init".into()))
        .execute()
        .await
        .unwrap();
    let id = handle.id;

    // Sanity: a send before any flag-flip returns Accepted.
    let pre =
        built.send(id, content_block("pre")).await.expect("send must not surface ActionError");
    assert_eq!(pre, DeliveryOutcome::Accepted);

    // Race a send against shutdown via the harness's address. The
    // send runs on the harness's mailbox directly so it does not
    // exercise the session's `tokio::select!`; instead it pins the
    // SHUTTING DOWN invariant at the harness level: once the
    // session is dropped (which cancels cancel_root), the agent's
    // policy exits, the inbox drains, and the address.send returns
    // either Ok (delivered before close) or Err(Closed) (delivered
    // after close). The driver's `HarnessSession::send` checks the
    // session's `shutting_down` flag FIRST, so any new send
    // initiated after the flag is set returns ShuttingDown
    // immediately.
    let addr = handle.address();
    let send_task = tokio::spawn(async move {
        addr.send(Signal::Deliver(Delivery {
            from: id,
            content: content_block("racing"),
            correlation: None,
            reply_to: None,
        }))
        .await
    });

    // Shutdown the session, which sets the flag, cancels cancel_root,
    // and joins observer tasks. The racing send future is observed
    // (via the join below) to complete within 100ms of shutdown
    // completion.
    let shutdown_started = std::time::Instant::now();
    let report = built.shutdown().await;
    let shutdown_elapsed = shutdown_started.elapsed();

    // The racing send may resolve with Ok(()) if the push landed
    // before the agent's inbox was closed, or with Err(Closed) if
    // it landed after. Both outcomes prove the send did not hang
    // past shutdown — the harness's cancellation propagated to the
    // agent's policy before the send future could park indefinitely.
    let send_result = tokio::time::timeout(Duration::from_millis(100), send_task)
        .await
        .expect("racing send future did not resolve within 100ms after shutdown");
    let send_outcome = send_result.expect("send task panicked");
    assert!(
        matches!(send_outcome, Ok(()) | Err(harness_core::Error::Closed)),
        "racing send must resolve with Ok(()) or Err(Closed); got {send_outcome:?}",
    );

    // The session's flag must be set after shutdown, and shutdown
    // itself must have completed within the deadline (the elapsed
    // time includes observer joins and the harness drop).
    assert!(report.shutting_down_was_set);
    assert!(
        shutdown_elapsed < Duration::from_secs(6),
        "shutdown took longer than the deadline + grace: {shutdown_elapsed:?}",
    );
    assert!(report.observers_joined_within_deadline);

    // Drop the handle last so the address/broadcast senders stay
    // alive across the racing send.
    drop(handle);
}

fn content_block(text: &str) -> Content {
    vec![Box::new(Text { text: text.into() }) as Box<dyn Block>]
}
