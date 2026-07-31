//! Acceptance tests for the Chat turn lifecycle (spec §12.1).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ScriptStep;
use common::ScriptedProvider;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Event;
use harness_core::Harness;
use harness_core::ObservedEvent;
use harness_core::Seed;
use harness_core::event::AgentFinished;

/// Drain the harness envelope broadcast bus until `expected_finished`
/// `AgentFinished` events are observed, or `timeout` elapses. Mirrors
/// `common::drain_bus` but takes the post-Phase-2.6 envelope receiver
/// and returns the inner `Arc<dyn Event>` list so call sites keep
/// their `for ev in &events { ev.as_any()... }` shape.
async fn drain_bus_envelope(
    mut rx: tokio::sync::broadcast::Receiver<Arc<ObservedEvent>>,
    expected_finished: usize,
    timeout: Duration,
) -> Vec<Arc<dyn Event>> {
    assert!(expected_finished > 0, "expected_finished must be > 0");
    match tokio::time::timeout(timeout, async {
        let mut out = Vec::new();
        let mut seen = 0usize;
        while seen < expected_finished {
            match rx.recv().await {
                Ok(observed) => {
                    let ev = observed.event.clone();
                    if ev.as_any().downcast_ref::<AgentFinished>().is_some() {
                        seen += 1;
                    }
                    out.push(ev);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        out
    })
    .await
    {
        Ok(events) => events,
        Err(_) => panic!(
            "drain_bus_envelope: timed out after {timeout:?} waiting for {expected_finished} AgentFinished"
        ),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn single_turn_no_tools() {
    let provider = ScriptedProvider::new(vec![ScriptStep::deltas("hello world")]);

    let harness = Harness::builder().build();
    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness.spawn(agent, Seed::Prompt("hi".into())).execute().await.unwrap();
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
    let provider = ScriptedProvider::new(vec![ScriptStep::deltas("ok")]);

    let harness = Harness::builder().build();
    let rx = harness.subscribe();

    let agent = Agent::new(provider, Arc::new(Chat));
    let handle = harness.spawn(agent, Seed::Prompt("go".into())).execute().await.unwrap();

    let events = drain_bus_envelope(rx, 1, Duration::from_secs(3)).await;
    let kinds: Vec<&str> = events.iter().map(|e| common::event_kind(&**e)).collect();
    let _ = handle.join().await.unwrap();

    for needed in
        ["agent_spawned", "turn_started", "message_appended", "turn_completed", "agent_finished"]
    {
        assert!(kinds.contains(&needed), "missing {needed} in {kinds:?}");
    }
}
