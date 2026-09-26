use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::Content;
use harness_core::Harness;
use harness_core::Signal;
use harness_core::Text;
use harness_policies::Service;
use harness_testing::EchoTool;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

fn text(text: &str) -> Content {
    vec![Box::new(Text { text: text.into() })]
}

#[tokio::test(flavor = "multi_thread")]
async fn service_ends_when_inbox_closes() {
    let provider = ScriptedProvider::new(Vec::new());
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(Service));
    let handle = harness.spawn(agent).prompt("").execute().await.unwrap();
    drop(handle);
    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    let saw_finished = events.iter().any(|e| e.as_any().downcast_ref::<AgentFinished>().is_some());
    assert!(saw_finished, "Service agent should emit AgentFinished when its inbox closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn service_two_agents_exchange_messages() {
    let a_provider = ScriptedProvider::new(vec![Step::text("reply-a")]);
    let b_provider = ScriptedProvider::new(vec![Step::text("reply-b")]);
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let a_agent = Agent::new(a_provider, Arc::new(Service));
    let b_agent = Agent::new(b_provider, Arc::new(Service));
    let a_handle = harness.spawn(a_agent).prompt("").execute().await.unwrap();
    let b_handle = harness.spawn(b_agent).prompt("").execute().await.unwrap();
    let a_id = a_handle.id();
    let b_id = b_handle.id();
    let a_addr = a_handle.address();
    let b_addr = b_handle.address();
    harness.send(&a_addr, text("hi a")).await.unwrap();
    drop(a_addr);
    drop(b_addr);
    drop(a_handle);
    drop(b_handle);
    let events = harness_testing::drain_bus(rx, 2, Duration::from_secs(3)).await;
    let mut a_finished = false;
    let mut b_finished = false;
    for ev in &events {
        if let Some(af) = ev.as_any().downcast_ref::<AgentFinished>() {
            if af.agent == a_id {
                a_finished = true;
            } else if af.agent == b_id {
                b_finished = true;
            }
        }
    }
    assert!(
        a_finished && b_finished,
        "both Service agents should finish (got a={a_finished} b={b_finished})"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn service_calls_model_again_after_tool_dispatch() {
    // A delivery whose first model response is a tool call must be followed by
    // another model call that sees the tool result, before the next signal
    // (the interrupt) is handled.
    let provider = ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", json!({"text": "ping"})),
        Step::text("done"),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(Service)).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).prompt("").execute().await.unwrap();
    let addr = handle.address();
    harness.send(&addr, text("use echo")).await.unwrap();
    addr.send(Signal::Interrupt).await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Service must finish on interrupt")
        .unwrap();
    assert_eq!(msg.text(), "done");
    assert_eq!(provider.calls(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn close_then_join_ends_a_service_after_its_queued_work() {
    let provider = ScriptedProvider::new(vec![Step::text("answered")]);
    let harness = Harness::builder().build();
    let handle = harness.spawn(Agent::new(provider, Arc::new(Service))).prompt("").execute().await;
    let handle = handle.unwrap();
    harness.send(&handle.address(), text("question")).await.unwrap();
    handle.close();
    let err = harness.send(&handle.address(), text("too late")).await.unwrap_err();
    assert!(matches!(err, harness_core::Error::Closed), "{err:?}");

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("a closed service finishes")
        .unwrap();
    assert_eq!(msg.text(), "answered");
    harness.shutdown().await;
}
