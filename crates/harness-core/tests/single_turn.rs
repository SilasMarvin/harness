//! Single-turn lifecycle: final content and the emitted event sequence.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ToolLoop;
use harness_core::Agent;
use harness_core::Event;
use harness_core::Harness;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

#[tokio::test(flavor = "multi_thread")]
async fn single_turn_no_tools() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("hello world").streamed()]));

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
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("ok").streamed()]));

    let harness = Harness::builder().build();
    let rx = harness.subscribe();

    let agent = Agent::new(provider, Arc::new(ToolLoop));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();

    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    let kinds: Vec<&str> = events.iter().map(|e| e.tag()).collect();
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

#[tokio::test]
async fn streamed_tool_input_is_telemetry_shaped_like_a_text_delta() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", serde_json::json!({"text": "hi"})).streamed(),
        Step::text("done"),
    ]));
    let journal = Arc::new(harness_testing::MemoryJournal::new());
    let harness = Harness::builder().journal(journal.clone()).build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(harness_testing::EchoTool));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    handle.join().await.unwrap();

    let deltas: Vec<_> = events
        .iter()
        .filter_map(|e| match &**e {
            Event::ToolInputDelta(d) => Some((d.agent, d.call, &*d.tool_use, &*d.name, &*d.json)),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, [(handle.id(), 1, "c1", "echo", r#"{"text":"hi"}"#)]);
    assert!(!journal.records().iter().any(|r| matches!(*r.event, Event::ToolInputDelta(_))));
    harness.shutdown().await;
}

#[tokio::test]
async fn an_unset_model_resolves_to_the_provider_default_before_the_attempt() {
    for (model, expected) in [(None, ScriptedProvider::MODEL), (Some("chosen"), "chosen")] {
        let provider = Arc::new(ScriptedProvider::new(vec![Step::text("ok")]));
        let harness = Harness::builder().build();
        let rx = harness.subscribe();
        let params =
            harness_core::ModelParams { model: model.map(Into::into), ..Default::default() };
        let agent = Agent::new(provider.clone(), Arc::new(ToolLoop)).params(params);
        let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;

        let attempted: Vec<&str> = events
            .iter()
            .filter_map(|e| match &**e {
                Event::ModelAttemptStarted(a) => Some(a.model.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(attempted, [expected]);
        assert_eq!(provider.requests()[0].params.model.as_deref(), Some(expected));
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn the_handle_sums_the_agents_model_calls() {
    let usage = |input_tokens, output_tokens, cache_read_input_tokens| harness_core::Usage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens: 0,
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", serde_json::json!({"text": "hi"})).usage(usage(10, 2, 0)),
        Step::text("done").usage(usage(5, 1, 7)),
    ]));
    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(harness_testing::EchoTool));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();

    let expected = harness_core::AgentUsage { model_calls: 2, tokens: usage(15, 3, 7) };
    assert_eq!(handle.usage(), expected);
    harness.shutdown().await;
}
