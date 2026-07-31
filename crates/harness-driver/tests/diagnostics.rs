//! Regression coverage for the correlated driver diagnostic report.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Harness;
use harness_driver::DriverSession;
use harness_driver::WaitOutcome;

#[tokio::test(flavor = "multi_thread")]
async fn diagnose_correlates_a_scripted_provider_failure() {
    // An empty script makes the provider emit its deterministic exhaustion
    // error without touching the network.
    let session =
        DriverSession::builder(Harness::builder()).try_build().unwrap().into_harness().unwrap();
    let handle = session
        .harness()
        .spawn(
            Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(Chat)),
            harness_core::Seed::Prompt("diagnostic failure".into()),
        )
        .execute()
        .await
        .unwrap();
    let agent = handle.id;

    let wait = session.wait_for_finished(agent, Duration::from_secs(2)).await;
    assert!(matches!(wait, WaitOutcome::Satisfied(_)));
    let report = session.diagnose(agent, wait);

    assert!(report.elapsed > Duration::ZERO);
    assert!(report.event_summary.iter().any(|kind| kind == "agent_finished"));
    assert!(report.agent_join.is_err());
    assert!(report.sink_errors.is_empty());

    // The diagnostic report reconstructs the join result from the observed
    // terminal event, so the caller need not consume the original handle
    // before inspecting the report.
    drop(handle);
    let _ = session.shutdown().await;
}
