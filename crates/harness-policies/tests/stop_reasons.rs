use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::StopReason;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::json;

/// Runs one agent under `policy` against `steps` and returns its result and the number of model
/// calls it made.
async fn run(policy: Arc<dyn Policy>, steps: Vec<Step>) -> (Result<Arc<Message>>, usize) {
    let provider = ScriptedProvider::new(steps);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("policy must finish");
    harness.shutdown().await;
    (result, provider.calls())
}

fn policies() -> [(&'static str, Arc<dyn Policy>); 2] {
    [("chat", Arc::new(Chat)), ("collaborative", Arc::new(Collaborative::new()))]
}

#[tokio::test(flavor = "multi_thread")]
async fn end_turn_finishes() {
    for (name, policy) in policies() {
        let (result, calls) = run(policy, vec![Step::text("done")]).await;
        assert_eq!(result.expect(name).text(), "done", "{name}");
        assert_eq!(calls, 1, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_sequence_finishes() {
    for (name, policy) in policies() {
        let steps = vec![Step::text("cut").stop(StopReason::StopSequence)];
        let (result, calls) = run(policy, steps).await;
        assert_eq!(result.expect(name).text(), "cut", "{name}");
        assert_eq!(calls, 1, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_use_dispatches_and_continues() {
    for (name, policy) in policies() {
        let steps = vec![Step::tool_call("c1", "echo", json!({"text": "hi"})), Step::text("done")];
        let (result, calls) = run(policy, steps).await;
        assert_eq!(result.expect(name).text(), "done", "{name}");
        assert_eq!(calls, 2, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_calls_the_model_again() {
    for (name, policy) in policies() {
        let steps = vec![Step::text("partial").stop(StopReason::Pause), Step::text("resumed")];
        let (result, calls) = run(policy, steps).await;
        assert_eq!(result.expect(name).text(), "resumed", "{name}");
        assert_eq!(calls, 2, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn max_tokens_refusal_and_other_fail() {
    let reasons = [StopReason::MaxTokens, StopReason::Refusal, StopReason::Other("mystery".into())];
    for (name, policy) in policies() {
        for reason in reasons.clone() {
            let steps = vec![Step::text("x").stop(reason.clone())];
            let (result, calls) = run(policy.clone(), steps).await;
            match result {
                Err(Error::UnexpectedStop(got)) => assert_eq!(got, reason, "{name}"),
                other => panic!("{name}: expected UnexpectedStop({reason:?}), got {other:?}"),
            }
            assert_eq!(calls, 1, "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_uses_under_end_turn_are_answered_and_continue() {
    for (name, policy) in policies() {
        let steps = vec![
            Step::tool_call("c1", "echo", json!({"text": "hi"})).stop(StopReason::EndTurn),
            Step::text("done"),
        ];
        let (result, calls) = run(policy, steps).await;
        assert_eq!(result.expect(name).text(), "done", "{name}");
        assert_eq!(calls, 2, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_uses_under_a_failing_stop_are_answered_before_failing() {
    for (name, policy) in policies() {
        let provider = ScriptedProvider::new(vec![
            Step::tool_call("c1", "echo", json!({"text": "hi"})).stop(StopReason::MaxTokens),
        ]);
        let journal = MemoryJournal::new();
        let harness = Harness::builder().journal(journal.clone()).build();
        let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let id = handle.id();
        let result = handle.join().await;
        assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::MaxTokens))), "{name}");
        let history = harness_core::project(
            journal.records().into_iter().filter(|r| r.event.agent() == Some(id)),
        );
        check_tool_pairing(&history).unwrap_or_else(|e| panic!("{name}: {e}"));
        harness.shutdown().await;
    }
}
