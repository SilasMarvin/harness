//! Single-turn lifecycle: final content and the emitted event sequence.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ToolLoop;
use harness_core::Agent;
use harness_core::Harness;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

#[tokio::test(flavor = "multi_thread")]
async fn single_turn_no_tools() {
    let provider = ScriptedProvider::new(vec![Step::text("hello world").streamed()]);

    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(ToolLoop));
    let mut handle = harness.spawn(agent).prompt("hi").execute().await.unwrap();
    let msg = handle.join().await.unwrap();

    let texts: Vec<String> = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(texts, vec!["hello world".to_string()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_emits_expected_event_sequence() {
    let provider = ScriptedProvider::new(vec![Step::text("ok").streamed()]);

    let harness = Harness::builder().build();
    let rx = harness.subscribe();

    let agent = Agent::new(provider, Arc::new(ToolLoop));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();

    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    let kinds: Vec<&str> = events.iter().map(|e| common::event_kind(&**e)).collect();
    let _ = handle.join().await.unwrap();

    for needed in [
        "agent_spawned",
        "model_call_started",
        "message_appended",
        "model_call_completed",
        "agent_finished",
    ] {
        assert!(kinds.contains(&needed), "missing {needed} in {kinds:?}");
    }
}
