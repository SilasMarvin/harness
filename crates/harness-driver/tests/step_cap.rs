//! Phase 4.5 acceptance: `TuiSession::drain_until_quiescent` returns
//! `Err(StepError::CapExceeded { cap })` rather than panicking when
//! the runtime fails to quiesce within the configured cap.
//!
//! Phase 4.5 migrates this from `DriverTui::drain_until_quiescent` (via
//! `DriverSession::tui_mut()`) onto `TuiSession::drain_until_quiescent`
//! reached through `BuiltSession::into_tui()`. The test pins the
//! `Result<StepOutcome, StepError>` contract on the typed view.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::TextDelta;

#[tokio::test(flavor = "multi_thread")]
async fn drain_until_quiescent_returns_cap_exceeded_for_never_quiescing_runtime() {
    let built = harness_driver::DriverSession::builder(Harness::builder())
        .mode(harness_driver::EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();

    // Spawn an `Interactive` agent so the harness is live.
    let harness_arc = built.harness().clone();
    let provider = ScriptedProvider::new(vec![]);
    let agent = Agent::new(provider, Arc::new(Interactive));
    let _handle = harness_arc
        .spawn(agent)
        .prompt("init")
        .execute()
        .await
        .expect("spawn");

    // Project onto the typed TUI view so we can configure the cap
    // and drive `drain_until_quiescent`.
    let mut tui = built
        .into_tui()
        .expect("WithTui session must project onto TuiSession");

    // Tighten the cap. The default is `DRAIN_UNTIL_QUIESCENT_CAP`
    // (100,000); 1 is the smallest non-zero value and guarantees
    // the loop's iteration-2 cap check fires after the first step
    // drains the seeded synthetic event.
    let cap = 1usize;
    tui.set_step_cap(cap);

    // Seed the runtime with a synthetic harness event. The first
    // `step()` drains it (returning `Drew`), the second iteration's
    // `if count >= cap` fires and returns the typed
    // `Err(StepError::CapExceeded)`.
    let synthetic: Arc<dyn harness_core::Event> = Arc::new(TextDelta {
        agent: harness_core::AgentId::alloc(),
        text: "x".into(),
    });
    tui.inject_harness(synthetic.clone());

    let outcome = tui.drain_until_quiescent().await;
    match outcome {
        Err(harness_driver::StepError::CapExceeded { cap: got }) => {
            assert_eq!(got, cap, "CapExceeded must report the configured cap");
        }
        other => panic!(
            "expected Err(StepError::CapExceeded {{ cap: {cap} }}), got {other:?}"
        ),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_until_quiescent_returns_ok_for_quiescent_runtime() {
    // Counterpart: when the runtime is idle, `drain_until_quiescent`
    // returns `Ok(StepOutcome::NoOp)` without panicking. Together
    // with the cap-exceeded test this proves the
    // `Result<StepOutcome, StepError>` contract on the typed view.
    let built = harness_driver::DriverSession::builder(Harness::builder())
        .mode(harness_driver::EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();

    let harness_arc = built.harness().clone();
    let provider = ScriptedProvider::new(vec![]);
    let agent = Agent::new(provider, Arc::new(Interactive));
    let _handle = harness_arc
        .spawn(agent)
        .prompt("init")
        .execute()
        .await
        .expect("spawn");

    let mut tui = built
        .into_tui()
        .expect("WithTui session must project onto TuiSession");
    let outcome = tui.drain_until_quiescent().await;
    assert!(
        matches!(outcome, Ok(harness_driver::StepOutcome::NoOp)),
        "expected Ok(StepOutcome::NoOp) on a quiescent runtime, got {outcome:?}"
    );
}
