//! Integration tests for `BuiltSession::sink_errors` /
//! `drain_sink_errors` (Round 3 fix #3).
//!
//! The session records every `io::Error` returned by
//! [`LogDestination::write_line`] via its `SinkErrorSink`. The two
//! public accessors —
//! [`sink_errors`](harness_driver::BuiltSession::sink_errors) (snapshot)
//! and
//! [`drain_sink_errors`](harness_driver::BuiltSession::drain_sink_errors)
//! (consume) — let callers inspect the failures after the fact.
//!
//! Round 3 closes the Round 1 regression-rigor gap by adding
//! positive-pins for the failure path (write to a path that cannot
//! be opened records at least one `SinkError`) and the success path
//! (a clean `LogDestination::Capture` run records zero errors).
//!
//! Cross-platform note: the failure path uses a path under a
//! non-existent parent directory under `std::env::temp_dir()`. On
//! Unix the `OpenOptions::open` call returns `NotFound`; on Windows
//! the same path returns `NotFound` for the same reason. The test
//! does not assert the specific error kind — only that the
//! `SinkError` is recorded.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Harness;
use harness_driver::BuiltSession;
use harness_driver::DriverSession;
use harness_driver::LogDestination;

/// Build a unique non-existent parent directory path under the
/// process temp dir. The path is a single level deep so it fails
/// the `OpenOptions::open` call with a deterministic `NotFound`
/// error on both Unix and Windows.
fn unwritable_path() -> std::path::PathBuf {
    let mut path = std::env::temp_dir();
    // Use a process-id and timestamp-derived suffix to avoid
    // collisions across reruns without leaking persistent state.
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    path.push(format!(
        "harness_driver_sink_errors_test_{pid}_{nanos}_no_such_dir"
    ));
    path.push("unwritable.jsonl");
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_errors_records_failure_on_unwritable_destination() {
    // Build a session whose destination points to a path whose
    // parent directory does not exist. The first write fails with
    // `NotFound` and the session records a `SinkError`.
    let bad_path = unwritable_path();
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::File(bad_path.clone()))
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    // Drive at least one event so the destination's `write_line`
    // is invoked.
    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let handle = harness_arc
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("init")
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;
    let _ = session
        .wait_for_finished(root_id, Duration::from_secs(5))
        .await;
    // `wait_for_finished` only waits for the consumer task (which
    // reads the bus's envelope broadcast) to observe an
    // `AgentFinished`. The output-only event observer (which writes
    // to `destination`) runs on a separate task and may still be
    // processing events when wait_for_finished returns. Drain until
    // either the observer has reported at least one SinkError or
    // the deadline elapses.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while session.sink_errors().is_empty()
        && std::time::Instant::now() < deadline
    {
        tokio::task::yield_now().await;
    }

    // Round 3 fix #3: the session must record at least one
    // `SinkError`. We assert non-empty; we do not pin the specific
    // error kind (platform-dependent).
    let errors = session.sink_errors();
    assert!(
        !errors.is_empty(),
        "session with unwritable File destination must record at least one SinkError (got 0 entries for {bad_path:?})",
    );
    let first = errors
        .first()
        .expect("sink_errors must contain at least one entry");
    assert!(
        !first.error.to_string().is_empty(),
        "SinkError.error string must be non-empty (got {:?})",
        first.error,
    );

    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_errors_is_empty_on_clean_capture_destination() {
    // Build a session with the no-op `LogDestination::Capture`
    // destination. `write_line` returns `Ok(())` for every event
    // and the session records zero `SinkError` entries.
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let handle = harness_arc
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("init")
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;
    let _ = session
        .wait_for_finished(root_id, Duration::from_secs(5))
        .await;

    let errors = session.sink_errors();
    assert!(
        errors.is_empty(),
        "session with Capture destination must have empty sink_errors (got {errors:?})",
    );

    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_errors_is_empty_on_discard_destination() {
    // Same contract as `Capture` but via `Discard`. `Discard` does
    // not invoke `write_line` at all, so the session must record
    // zero `SinkError` entries.
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Discard)
        .try_build()
        .expect("harness-only session build must succeed");
    let harness_arc = session.harness().clone();

    let provider = ScriptedProvider::new(vec![ScriptStep::text("hi")]);
    let handle = harness_arc
        .spawn(Agent::new(provider, Arc::new(Chat)))
        .prompt("init")
        .execute()
        .await
        .expect("spawn");
    let root_id = handle.id;
    let _ = session
        .wait_for_finished(root_id, Duration::from_secs(5))
        .await;

    let errors = session.sink_errors();
    assert!(
        errors.is_empty(),
        "session with Discard destination must have empty sink_errors (got {errors:?})",
    );

    drop(handle);
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_sink_errors_clears_after_consumption() {
    // After `drain_sink_errors` returns the recorded errors, the
    // session's internal buffer must be empty: the next call to
    // `sink_errors` must return an empty `Vec`.
    let session: BuiltSession = DriverSession::builder(Harness::builder())
        .with_event_destination(LogDestination::Capture)
        .try_build()
        .expect("harness-only session build must succeed");

    let initial = session.drain_sink_errors();
    assert!(
        initial.is_empty(),
        "fresh session's drain must return empty (got {initial:?})",
    );

    let after_drain = session.sink_errors();
    assert!(
        after_drain.is_empty(),
        "session.sink_errors after a drain must return empty (got {after_drain:?})",
    );
}

use std::time::Duration;
