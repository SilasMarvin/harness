use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Limit;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Result;
use harness_core::StopReason;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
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
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("policy must finish");
    harness.shutdown().await;
    (result, provider.calls())
}

fn policies() -> [(&'static str, Arc<dyn Policy>); 2] {
    [
        ("chat", Arc::new(Chat::new(turns()))),
        ("collaborative", Arc::new(Collaborative::new(turns()))),
    ]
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
        let steps = vec![Step::tool_use("c1", "echo", json!({"text": "hi"})), Step::text("done")];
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

fn bounded(max: u32) -> [(&'static str, Arc<dyn Policy>); 2] {
    [
        ("chat", Arc::new(Chat::new(continuing(max)))),
        ("collaborative", Arc::new(Collaborative::new(continuing(max)))),
    ]
}

fn cut_off(text: &str) -> Step {
    Step::text(text).stop(StopReason::MaxTokens)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_off_reply_is_continued_with_the_given_prompt() {
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(1).unwrap(),
            prompt: "keep going".into(),
        },
        ..turns()
    };
    let policies: [(&str, Arc<dyn Policy>); 2] = [
        ("chat", Arc::new(Chat::new(turns.clone()))),
        ("collaborative", Arc::new(Collaborative::new(turns))),
    ];
    for (name, policy) in policies {
        let provider = Arc::new(ScriptedProvider::new(vec![cut_off("par"), Step::text("tial")]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), policy);
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert_eq!(handle.join().await.expect(name).text(), "tial", "{name}");
        let texts: Vec<String> = provider.requests()[1].messages.iter().map(|m| m.text()).collect();
        assert_eq!(texts, ["go", "par", "keep going"], "{name}");
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cut_off_replies_past_the_bound_fail() {
    for (max, steps) in [(0, 1), (2, 3)] {
        for (name, policy) in bounded(max) {
            let (result, calls) = run(policy, (0..steps).map(|_| cut_off("x")).collect()).await;
            assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::MaxTokens))), "{name}");
            assert_eq!(calls, steps, "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bound_counts_cut_off_replies_in_a_row() {
    for (name, policy) in bounded(1) {
        let steps = vec![
            cut_off("a"),
            Step::tool_use("c1", "echo", json!({"text": "hi"})).stop(StopReason::MaxTokens),
            Step::tool_use("c2", "echo", json!({"text": "hi"})),
            cut_off("b"),
            Step::text("done"),
        ];
        let provider = Arc::new(ScriptedProvider::new(steps));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let result = handle.join().await;
        assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::MaxTokens))), "{name}");
        assert_eq!(provider.calls(), 2, "{name}");
        harness.shutdown().await;
    }
    for (name, policy) in bounded(1) {
        let steps = vec![
            cut_off("a"),
            Step::tool_use("c1", "echo", json!({"text": "hi"})),
            Step::tool_use("c2", "echo", json!({"text": "hi"})).stop(StopReason::MaxTokens),
            Step::text("done"),
        ];
        let provider = Arc::new(ScriptedProvider::new(steps));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert_eq!(handle.join().await.expect(name).text(), "done", "{name}");
        let last = provider.requests()[3].messages.last().unwrap().clone();
        assert_eq!(last.role, harness_core::Role::Tool, "{name}");
        harness.shutdown().await;
    }
}

/// Ends the history with a system message, as a warning that turns run out does.
struct Notes;

#[async_trait]
impl Middleware<ContextUpdate> for Notes {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        let mut history = next.run(input).await?;
        history.push(Arc::new(Message::system("a note")));
        Ok(history)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_pass_counts_the_cut_off_replies_before_it_whatever_notes_follow_them() {
    for (name, policy) in bounded(1) {
        let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
        let agent = |steps: Vec<Step>| {
            let provider = Arc::new(ScriptedProvider::new(steps));
            Agent::new(provider, policy.clone()).layer_context(Arc::new(Notes))
        };
        let first = agent(vec![cut_off("a"), Step::error("down")]);
        let first = harness.spawn(first).prompt("go").execute().await.unwrap();
        assert!(matches!(first.join().await, Err(Error::Provider(_))), "{name}");
        let second = agent(vec![cut_off("b"), Step::text("done")]);
        let second = harness.resume(first.id(), second).execute().await.unwrap();
        let result = second.join().await;
        assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::MaxTokens))), "{name}");
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_and_other_fail() {
    let reasons = [StopReason::Refusal, StopReason::Other("mystery".into())];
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
            Step::tool_use("c1", "echo", json!({"text": "hi"})).stop(StopReason::EndTurn),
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
            Step::tool_use("c1", "echo", json!({"text": "hi"})).stop(StopReason::Refusal),
        ]));
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let agent = Agent::new(provider.clone(), policy).tool(Arc::new(EchoTool));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let id = handle.id();
        let result = handle.join().await;
        assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::Refusal))), "{name}");
        let history = harness_testing::transcript(
            journal.records().into_iter().filter(|r| r.event.agent() == Some(id)),
        );
        check_tool_pairing(&history).unwrap_or_else(|e| panic!("{name}: {e}"));
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_chat_returns_a_finished_answer_and_fails_a_cut_short_one_again() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    for (first, expected) in [(Step::text("done"), Ok("done")), (cut_short(), Err(()))] {
        let chat = Chat::new(turns());
        let agent = Agent::new(Arc::new(ScriptedProvider::new(vec![first])), Arc::new(chat));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let first_result = handle.join().await.map(|m| m.text());

        let provider = Arc::new(ScriptedProvider::new(Vec::new()));
        let resumed = Agent::new(provider.clone(), Arc::new(Chat::new(turns())));
        let resumed = harness.resume(handle.id(), resumed).execute().await.unwrap();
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

    let empty =
        Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(Chat::new(turns())));
    let empty = harness.spawn(empty).execute().await.unwrap();
    assert!(matches!(empty.join().await, Err(Error::Failed(_))));
    harness.shutdown().await;
}

fn cut_short() -> Step {
    Step::text("trunc").stop(StopReason::MaxTokens)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_use_stop_without_tool_uses_fails() {
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::text("hmm").stop(StopReason::ToolUse)]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness
        .spawn(Agent::new(provider, Arc::new(Chat::new(turns()))))
        .prompt("go")
        .execute()
        .await
        .unwrap();
    let result = handle.join().await;
    assert!(matches!(result, Err(Error::UnexpectedStop(StopReason::ToolUse))), "{result:?}");
    harness.shutdown().await;
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}

/// Turns that continue up to `max` cut-off replies in a row, or fail at the first if `max` is 0.
fn continuing(max: u32) -> Turns {
    let on_max_tokens = match NonZeroU32::new(max) {
        Some(in_a_row) => OnMaxTokens::Continue { in_a_row, prompt: CONTINUE_PROMPT.into() },
        None => OnMaxTokens::Fail,
    };
    Turns { on_max_tokens, ..turns() }
}

#[tokio::test(flavor = "multi_thread")]
async fn max_turns_caps_the_model_calls_of_one_run() {
    let tool_call = |id: &str| Step::tool_use(id, "echo", json!({"text": "hi"}));
    for max in [2, 3] {
        let turns = Turns { max_turns: NonZeroU32::new(max), ..continuing(1) };
        let policies: [(&str, Arc<dyn Policy>); 2] = [
            ("chat", Arc::new(Chat::new(turns.clone()))),
            ("collaborative", Arc::new(Collaborative::new(turns))),
        ];
        for (name, policy) in policies {
            let steps = vec![tool_call("c1"), tool_call("c2"), Step::text("done")];
            let (result, calls) = run(policy, steps).await;
            if max == 3 {
                assert_eq!(result.expect(name).text(), "done", "{name}");
            } else {
                let Err(Error::BudgetExceeded { limit, max, spent }) = result else {
                    panic!("{name}: {result:?}");
                };
                assert_eq!((limit, max, spent), (Limit::TurnsPerLoop, 2, 2), "{name}");
            }
            assert_eq!(calls, max as usize, "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_off_reply_at_the_turn_cap_fails_without_asking_to_continue() {
    let turns = Turns { max_turns: NonZeroU32::new(1), ..continuing(1) };
    let provider = Arc::new(ScriptedProvider::new(vec![cut_off("par")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(Chat::new(turns)));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(result, Err(Error::BudgetExceeded { .. })), "{result:?}");
    assert_eq!(handle.snapshot().history.last().unwrap().text(), "par");
    harness.shutdown().await;
}
