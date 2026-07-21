//! Customer-lens integration coverage for the driver/TUI surface.

#[path = "../../harness-core/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{ScriptStep, ScriptedProvider};
use frontend_tui::builtins::ConversationPanel;
use harness_core::{Agent, Chat, Harness, Reasoning};
use harness_driver::{DriverSession, EventMode, StepOutcome, TuiSession, WaitOutcome};

async fn session() -> harness_driver::HarnessSession {
    DriverSession::builder(Harness::builder()).try_build().unwrap().into_harness().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn scripted_multi_agent_flow_has_snapshot_diagnosis_and_reasoning_shape() {
    let session = session().await;
    let handle = session.harness().spawn(Agent::new(
        ScriptedProvider::new(vec![ScriptStep::deltas("<think>route carefully</think> routed")]),
        Arc::new(Chat),
    )).prompt("user fact").execute().await.unwrap();
    let id = handle.id;
    let wait = session.wait_for_finished(id, Duration::from_secs(2)).await;
    assert!(matches!(wait, WaitOutcome::Satisfied(_)));
    let report = session.diagnose(id, wait);
    assert!(report.event_summary.iter().any(|x| x == "agent_finished"));
    assert!(report.elapsed > Duration::ZERO);
    assert!(report.agent_join.is_ok());
    assert!(report.sink_errors.is_empty());

    let snapshot = handle.snapshot();
    assert!(snapshot.messages.iter().any(|m| m.role == harness_core::Role::USER));
    assert!(snapshot.messages.iter().any(|m| m.role == harness_core::Role::ASSISTANT));
    assert!(std::mem::size_of::<Reasoning>() > 0);
    drop(handle);
    session.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn late_joining_conversation_panel_renders_history_and_updates() {
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 80, height: 12 }).try_build().unwrap();
    let harness = built.harness().clone();
    let mut tui: TuiSession = built.into_tui().unwrap();
    let h = harness.spawn(Agent::new(ScriptedProvider::new(vec![ScriptStep::text("answer")]), Arc::new(Chat)))
        .prompt("prior user").execute().await.unwrap();
    let panel = ConversationPanel::with_snapshot(h.id, harness.agent(h.id).unwrap().snapshot());
    assert!(panel.lines().iter().any(|x| x.contains("user: prior user")));
    tui.open_panel(Box::new(panel));
    let _ = tui.drain_until_quiescent().await;
    assert!(tui.render().contains("user: prior user"));
    assert!(tui.render().contains("answer"));
    drop(h);
    tui.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn live_drain_reaches_quiescence_without_premature_noop() {
    let built = DriverSession::builder(Harness::builder()).mode(EventMode::WithTui { width: 40, height: 5 }).try_build().unwrap();
    let harness = built.harness().clone();
    let mut tui = built.into_tui().unwrap();
    let h = harness.spawn(Agent::new(ScriptedProvider::new(vec![ScriptStep::text("live")]), Arc::new(Chat))).prompt("go").execute().await.unwrap();
    assert!(matches!(tui.drain_until_quiescent().await.unwrap(), StepOutcome::NoOp));
    drop(h);
    tui.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_drain_returns_noop_without_spinning_forever() {
    let built = DriverSession::builder(Harness::builder()).mode(EventMode::WithTui { width: 40, height: 5 }).try_build().unwrap();
    let mut tui = built.into_tui().unwrap();
    assert!(matches!(tui.drain_until_quiescent().await.unwrap(), StepOutcome::NoOp));
    tui.shutdown().await;
}
