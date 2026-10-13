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
    let provider = Arc::new(ScriptedProvider::new(steps));
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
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
        let provider = Arc::new(ScriptedProvider::new(vec![
            Step::tool_call("c1", "echo", json!({"text": "hi"})).stop(StopReason::MaxTokens),
        ]));
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder().journal(journal.clone()).build();
        let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
        let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let id = handle.id();
        let result = handle.join().await;
        assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::MaxTokens))), "{name}");
        let history = harness_core::transcript(
            journal.records().into_iter().filter(|r| r.event.agent() == Some(id)),
        );
        check_tool_pairing(&history).unwrap_or_else(|e| panic!("{name}: {e}"));
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_chat_returns_a_finished_answer_and_fails_a_cut_short_one_again() {
    let harness = Harness::builder().journal(Arc::new(MemoryJournal::new())).build();
    for (first, expected) in [(Step::text("done"), Ok("done")), (cut_short(), Err(()))] {
        let agent = Agent::new(Arc::new(ScriptedProvider::new(vec![first])), Arc::new(Chat));
        let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let first_result = handle.join().await.map(|m| m.text());

        let provider = Arc::new(ScriptedProvider::new(Vec::new()));
        let resumed = Agent::new(provider.clone(), Arc::new(Chat));
        let mut resumed = harness.spawn(resumed).resume_from(handle.id()).execute().await.unwrap();
        let result = resumed.join().await;
        assert_eq!(provider.calls(), 0, "the journaled reply is read, not asked for again");
        match expected {
            Ok(text) => assert_eq!(result.unwrap().text(), text),
            Err(()) => {
                assert!(first_result.is_err());
                assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::MaxTokens))));
            }
        }
    }

    let empty = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(Chat));
    let mut empty = harness.spawn(empty).execute().await.unwrap();
    assert!(matches!(empty.join().await, Err(Error::Policy(_))));
    harness.shutdown().await;
}

fn cut_short() -> Step {
    Step::text("trunc").stop(StopReason::MaxTokens)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_use_stop_without_tool_uses_fails() {
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::text("hmm").stop(StopReason::ToolUse)]));
    let harness = Harness::builder().build();
    let mut handle =
        harness.spawn(Agent::new(provider, Arc::new(Chat))).prompt("go").execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::ToolUse))), "{result:?}");
    harness.shutdown().await;
}
