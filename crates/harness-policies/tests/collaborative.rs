use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Role;
use harness_core::Text;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_policies::Collaborative;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

/// Closes the inbox of the agent that calls it.
struct CloseOwnInbox;

#[async_trait]
impl DynTool for CloseOwnInbox {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "close_own_inbox".into(),
            description: "Close the calling agent's inbox.".into(),
            schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        cx.close(cx.agent_id())?;
        Ok(ToolValue::text("inbox closed"))
    }
}

#[tokio::test]
async fn a_closed_inbox_with_no_input_ends_without_calling_the_model() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mailbox = harness.mailbox();
    harness.endpoint().close(mailbox.id()).unwrap();

    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap())))
            .instructions("be brief");
    let mut handle = harness.spawn(agent).inbox(&mailbox).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish once its inbox is closed")
        .expect("a closed inbox must end the policy without calling the model");
    assert_eq!(msg.text(), "");
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn closed_while_working_with_nothing_queued_it_ends_at_the_next_drain() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "close_own_inbox", json!({})),
        Step::tool_call("c2", "close_own_inbox", json!({})),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mailbox = harness.mailbox();

    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap())))
            .tool(Arc::new(CloseOwnInbox));
    let mut handle = harness.spawn(agent).prompt("go").inbox(&mailbox).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("a closed Collaborative must end")
        .unwrap();
    assert_eq!(msg.tool_uses()[0].id, "c1");
    assert_eq!(provider.calls(), 1, "the model's next call is not made");
    harness.shutdown().await;
}

#[tokio::test]
async fn queued_delivery_is_folded_into_history_on_current_thread_runtime() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "close_own_inbox", json!({})),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    main.send(mailbox.id(), vec![Box::new(Text { text: "from peer".into() })]).unwrap();

    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap())))
            .tool(Arc::new(CloseOwnInbox));
    let mut handle = harness.spawn(agent).prompt("go").inbox(&mailbox).execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish its turn")
        .unwrap();
    let request = &provider.requests()[0];
    let texts: Vec<String> = request.messages.iter().map(|m| m.text()).collect();
    assert_eq!(texts, vec!["go", "from peer"]);
    harness.shutdown().await;
}

/// Waits for `release` after signalling `entered`.
struct Gate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl DynTool for Gate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gate".into(),
            description: "Wait until released.".into(),
            schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolValue::text("released"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_while_working_it_answers_what_was_queued_then_ends() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "gate", json!({})),
        Step::tool_call("c2", "close_own_inbox", json!({})),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = Gate { entered: entered.clone(), release: release.clone() };
    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap())))
            .tool(Arc::new(gate))
            .tool(Arc::new(CloseOwnInbox));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), entered.notified()).await.unwrap();
    main.send(handle.id(), vec![Box::new(Text { text: "from peer".into() })]).unwrap();
    handle.close();
    release.notify_one();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.tool_uses()[0].id, "c2", "it ends after the turn that saw the delivery");
    assert_eq!(provider.calls(), 2);
    let last_input = provider.requests()[1].messages.last().unwrap().text();
    assert_eq!(last_input, "from peer", "the delivery queued before the close is answered");
    harness.shutdown().await;
}

#[tokio::test]
async fn closed_while_waiting_it_answers_what_was_queued_then_ends() {
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::tool_call("c1", "close_own_inbox", json!({}))]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    main.send(mailbox.id(), vec![Box::new(Text { text: "from peer".into() })]).unwrap();
    main.close(mailbox.id()).unwrap();

    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap())))
            .instructions("be brief")
            .tool(Arc::new(CloseOwnInbox));
    let mut handle = harness.spawn(agent).inbox(&mailbox).execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(provider.calls(), 1);
    let last_input = provider.requests()[0].messages.last().unwrap().text();
    assert_eq!(last_input, "from peer");
    harness.shutdown().await;
}

/// Fails unless its input has `"ok": true`.
struct Submit;

#[async_trait]
impl DynTool for Submit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "submit".into(),
            description: "Submit the answer.".into(),
            schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        if input["ok"] == json!(true) {
            Ok(ToolValue::text("accepted"))
        } else {
            Err(ToolError::message("rejected"))
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_on_tool_waits_for_a_call_that_succeeds() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "submit", json!({"ok": false})),
        Step::tool_call("c2", "submit", json!({"ok": true})),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(
        provider.clone(),
        Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap()).exit_on_tool("submit")),
    )
    .tool(Arc::new(Submit));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(provider.calls(), 2, "the rejected submit is shown to the model, which retries");
    harness.shutdown().await;
}

struct GatedSibling {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl DynTool for GatedSibling {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "sibling".into(),
            description: "Finish after the terminal result is appended.".into(),
            schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolValue::text("sibling result"))
    }
}

struct ReleaseSibling(Arc<tokio::sync::Notify>);

impl Drop for ReleaseSibling {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn terminal_first_batch(terminal_ok: bool, prior_success: bool) {
    let mut script = vec![Step::tool_calls(vec![
        ("terminal", "submit", json!({"ok":terminal_ok})),
        ("sibling", "sibling", json!({})),
    ])];
    if !terminal_ok {
        script.push(Step::text("continued"));
    }
    let provider = Arc::new(ScriptedProvider::new(script));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let _release = ReleaseSibling(release.clone());
    let agent = Agent::new(
        provider.clone(),
        Arc::new(Collaborative::new(NonZeroUsize::new(2).unwrap()).exit_on_tool("submit")),
    )
    .tool(Arc::new(Submit))
    .tool(Arc::new(GatedSibling { entered: entered.clone(), release: release.clone() }));
    let mut seed = vec![Arc::new(Message::user("go"))];
    if prior_success {
        seed.extend([
            Arc::new(Message::new(
                harness_core::Role::Assistant,
                vec![Box::new(harness_core::ToolUse {
                    id: "prior-terminal".into(),
                    name: "submit".into(),
                    input: json!({"ok":true}),
                })],
            )),
            Arc::new(Message::tool_results(vec![harness_core::ToolResult {
                id: "prior-terminal".into(),
                content: harness_core::text_content("accepted"),
                is_error: false,
            }])),
            Arc::new(Message::user("another turn")),
        ]);
    }
    let mut handle = harness.spawn(agent).seed(seed).execute().await.unwrap();
    let started = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.is_ok();
    let terminal_finished = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if let Event::ToolCallCompleted(done) = event.as_ref()
                && done.tool_use == "terminal"
            {
                break;
            }
        }
    })
    .await
    .is_ok();
    release.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(2), handle.join()).await;
    harness.shutdown().await;
    assert!(started && terminal_finished, "terminal must finish before the held sibling");
    let answer = finished.unwrap().unwrap();
    assert_eq!(provider.calls(), if terminal_ok { 1 } else { 2 });
    let snapshot = handle.snapshot();
    let requests = provider.requests();
    harness_testing::check_tool_pairing(&snapshot.history).unwrap();
    let batch = if terminal_ok {
        assert_eq!(answer.tool_uses().len(), 2);
        &snapshot.history
    } else {
        assert_eq!(answer.text(), "continued");
        &requests[1].messages
    };
    let last = batch.last().unwrap();
    assert_eq!(last.role, harness_core::Role::Tool);
    let last_result = last.content[0].as_any().downcast_ref::<harness_core::ToolResult>().unwrap();
    assert_eq!(last_result.id, "sibling", "terminal success cannot depend on history.last");
}

#[tokio::test]
async fn terminal_success_finishing_first_ends_without_an_extra_model_call() {
    terminal_first_batch(true, false).await;
}

#[tokio::test]
async fn terminal_failure_finishing_first_continues_after_a_successful_sibling() {
    terminal_first_batch(false, false).await;
}

#[tokio::test]
async fn prior_turn_terminal_success_does_not_end_a_current_failed_terminal_turn() {
    terminal_first_batch(false, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_with_no_history_waits_for_a_delivery() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("got it")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap())));
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.calls(), 0, "nothing to answer yet");
    main.send(handle.id(), vec![Box::new(Text { text: "task".into() })]).unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "got it");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_with_only_instructions_waits_for_a_delivery() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("got it")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new(NonZeroUsize::new(16).unwrap())))
            .instructions("be brief");
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.calls(), 0, "instructions alone ask for nothing");
    main.send(handle.id(), vec![Box::new(Text { text: "task".into() })]).unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "got it");
    let roles: Vec<Role> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::System, Role::User]);
    harness.shutdown().await;
}

#[tokio::test]
async fn deliveries_become_user_messages_holding_the_content_the_delivery_hook_builds() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("heard")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    main.send(mailbox.id(), harness_core::text_content("hi")).unwrap();

    let policy = Collaborative::new(NonZeroUsize::new(16).unwrap())
        .delivery_content(|d| harness_core::text_content(format!("{}: {}", d.from(), d.text())));
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let mut handle = harness.spawn(agent).inbox(&mailbox).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "heard");
    let user = &provider.requests()[0].messages[0];
    assert_eq!((user.role, user.text()), (Role::User, format!("{}: hi", main.id())));
    harness.shutdown().await;
}

#[tokio::test]
async fn the_forced_tool_call_can_be_turned_off() {
    for (policy, forced) in [
        (Collaborative::new(NonZeroUsize::new(16).unwrap()), true),
        (Collaborative::new(NonZeroUsize::new(16).unwrap()).force_tool_use(false), false),
    ] {
        let provider = Arc::new(ScriptedProvider::new(vec![Step::text("done")]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), Arc::new(policy));
        let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "done");
        let choice = &provider.requests()[0].params.tool_choice;
        assert_eq!(matches!(choice, harness_core::ToolChoice::Required), forced, "{choice:?}");
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_answer_ends_the_policy_once_its_condition_holds() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("first"), Step::text("second")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let (done, watch) = tokio::sync::watch::channel(false);
    let policy = Collaborative::new(NonZeroUsize::new(16).unwrap()).hold_until(move |_| {
        let mut watch = watch.clone();
        async move {
            let _ = watch.wait_for(|done| *done).await;
        }
    });
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(50), handle.join()).await;
    assert!(early.is_err(), "the first answer is held");
    assert_eq!(provider.calls(), 1);

    harness.endpoint().send(handle.id(), vec![Box::new(Text { text: "more".into() })]).unwrap();
    while provider.calls() < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let early = tokio::time::timeout(Duration::from_millis(50), handle.join()).await;
    assert!(early.is_err(), "an answer to a delivery is held too");

    done.send(true).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join()).await;
    assert_eq!(result.expect("released").unwrap().text(), "second");
    assert_eq!(provider.calls(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_inbox_ends_a_held_policy() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("answer")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let policy =
        Collaborative::new(NonZeroUsize::new(16).unwrap()).hold_until(|_| std::future::pending());
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(50), handle.join()).await;
    assert!(early.is_err(), "the answer is held");
    handle.close();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join()).await;
    assert_eq!(result.expect("closed").unwrap().text(), "answer");
    harness.shutdown().await;
}
