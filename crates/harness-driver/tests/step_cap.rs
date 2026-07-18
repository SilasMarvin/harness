//! Phase 4 acceptance: `DriverTui::step_until_idle` returns
//! `Err(StepError::CapExceeded { cap })` rather than panicking when
//! the runtime fails to quiesce within the configured cap.
//!
//! The test sets a tight cap and seeds the runtime with at least
//! one synthetic harness event. `step_until_idle`'s loop calls
//! `step()` repeatedly until `StepOutcome::NoOp`. With a tight cap,
//! the loop hits `count >= cap` on the iteration after the first
//! `Drew` outcome -- returning the typed
//! `StepError::CapExceeded { cap }` instead of panicking.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::TextDelta;

#[tokio::test(flavor = "multi_thread")]
async fn step_until_idle_returns_cap_exceeded_for_never_quiescing_runtime() {
    let mut session = harness_driver::DriverSession::builder(Harness::builder())
        .mode(harness_driver::EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();

    // Spawn an `Interactive` agent so the harness is live.
    let harness_arc = session.harness().clone();
    let provider = ScriptedProvider::new(vec![]);
    let agent = Agent::new(provider, Arc::new(Interactive));
    let _handle = harness_arc
        .spawn(agent)
        .prompt("init")
        .execute()
        .await
        .expect("spawn");

    // Tighten the cap. The default is `STEP_UNTIL_IDLE_CAP`
    // (100,000); 1 is the smallest non-zero value and guarantees
    // the loop's iteration-2 cap check fires after the first step
    // drains the seeded synthetic event.
    let cap = 1usize;
    {
        let tui = session
            .tui_mut()
            .expect("WithTui session must have a tui");
        tui.set_step_cap(cap);
    }

    // Seed the runtime with a synthetic harness event. The first
    // `step()` drains it (returning `Drew`), the second iteration's
    // `if count >= cap` fires and returns the typed
    // `Err(StepError::CapExceeded)`.
    let synthetic: Arc<dyn harness_core::Event> = Arc::new(TextDelta {
        agent: harness_core::AgentId::alloc(),
        text: "x".into(),
    });
    {
        let tui = session
            .tui_mut()
            .expect("WithTui session must have a tui");
        tui.inject_harness(synthetic.clone());
    }

    let tui = session.tui_mut().expect("WithTui session must have a tui");
    let outcome = tui.step_until_idle().await;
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
async fn step_until_idle_returns_ok_for_quiescent_runtime() {
    // Counterpart: when the runtime is idle, `step_until_idle`
    // returns `Ok(StepOutcome::NoOp)` without panicking. Together
    // with the cap-exceeded test this proves the
    // `Result<StepOutcome, StepError>` contract.
    let mut session = harness_driver::DriverSession::builder(Harness::builder())
        .mode(harness_driver::EventMode::WithTui { width: 40, height: 5 })
        .try_build()
        .unwrap();

    let harness_arc = session.harness().clone();
    let provider = ScriptedProvider::new(vec![]);
    let agent = Agent::new(provider, Arc::new(Interactive));
    let _handle = harness_arc
        .spawn(agent)
        .prompt("init")
        .execute()
        .await
        .expect("spawn");

    let tui = session.tui_mut().expect("WithTui session must have a tui");
    let outcome = tui.step_until_idle().await;
    assert!(
        matches!(outcome, Ok(harness_driver::StepOutcome::NoOp)),
        "expected Ok(StepOutcome::NoOp) on a quiescent runtime, got {outcome:?}"
    );
}
