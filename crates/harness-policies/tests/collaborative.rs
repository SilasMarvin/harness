use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Address;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Role;
use harness_core::Signal;
use harness_core::Text;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_policies::Collaborative;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

/// Sends `Interrupt` to the agent that calls it.
struct InterruptSelf {
    addr: Address,
}

#[async_trait]
impl DynTool for InterruptSelf {
    fn name(&self) -> &str {
        "interrupt_self"
    }
    fn description(&self) -> &str {
        "Send an interrupt to the calling agent."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.addr.send(Signal::Interrupt).await?;
        Ok(ToolValue::text("interrupt sent"))
    }
}

#[tokio::test]
async fn interrupt_before_first_call_ends_without_calling_model() {
    let provider = ScriptedProvider::new(Vec::new());
    let harness = Harness::builder().build();
    let mailbox = harness.mailbox();
    mailbox.address().send(Signal::Interrupt).await.unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new()));
    let seed = vec![Arc::new(Message::user("hi")), Arc::new(Message::assistant("earlier"))];
    let mut handle = harness.spawn(agent).history(seed).inbox(&mailbox).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish on interrupt")
        .expect("interrupt must end the policy without calling the model");
    assert_eq!(msg.text(), "earlier");
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn interrupt_during_run_ends_before_next_model_call() {
    // The only scripted step is a tool call that interrupts the agent. If the
    // policy called the model again, the exhausted script would fail the agent.
    let provider = ScriptedProvider::new(vec![Step::tool_call("c1", "interrupt_self", json!({}))]);
    let harness = Harness::builder().build();
    let mailbox = harness.mailbox();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new()))
        .tool(Arc::new(InterruptSelf { addr: mailbox.address() }));
    let mut handle = harness.spawn(agent).prompt("go").inbox(&mailbox).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish on interrupt")
        .expect("interrupt must end the policy without another model call");
    assert_eq!(msg.tool_uses().len(), 1);
    assert_eq!(msg.tool_uses()[0].name, "interrupt_self");
    assert_eq!(provider.calls(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn queued_delivery_is_folded_into_history_on_current_thread_runtime() {
    let provider = ScriptedProvider::new(vec![Step::tool_call("c1", "interrupt_self", json!({}))]);
    let harness = Harness::builder().build();
    let mailbox = harness.mailbox();
    harness
        .send(&mailbox.address(), vec![Box::new(Text { text: "from peer".into() })])
        .await
        .unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new()))
        .tool(Arc::new(InterruptSelf { addr: mailbox.address() }));
    let mut handle = harness.spawn(agent).prompt("go").inbox(&mailbox).execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish on interrupt")
        .unwrap();
    let request = &provider.requests()[0];
    let texts: Vec<String> = request.messages.iter().map(|m| m.text()).collect();
    assert_eq!(texts, vec!["go", "from peer"]);
    harness.shutdown().await;
}

/// Fails unless its input has `"ok": true`.
struct Submit;

#[async_trait]
impl DynTool for Submit {
    fn name(&self) -> &str {
        "submit"
    }
    fn description(&self) -> &str {
        "Submit the answer."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn call(&self, input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        if input["ok"] == json!(true) {
            Ok(ToolValue::text("accepted"))
        } else {
            Err(ToolError::message("rejected"))
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_on_tool_waits_for_a_call_that_succeeds() {
    let provider = ScriptedProvider::new(vec![
        Step::tool_call("c1", "submit", json!({"ok": false})),
        Step::tool_call("c2", "submit", json!({"ok": true})),
    ]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new().exit_on_tool("submit")))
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
    fn name(&self) -> &str {
        "sibling"
    }
    fn description(&self) -> &str {
        "Finish after the terminal result is appended."
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn call(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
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
    let provider = ScriptedProvider::new(script);
    let harness = Harness::builder()
        .config(harness_core::RuntimeConfig {
            max_tool_concurrency: std::num::NonZeroUsize::new(2).unwrap(),
            ..Default::default()
        })
        .build();
    let mut events = harness.subscribe();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let _release = ReleaseSibling(release.clone());
    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new().exit_on_tool("submit")))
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
            Arc::new(Message::tool_results(vec![Box::new(harness_core::ToolResult {
                id: "prior-terminal".into(),
                content: harness_core::text_content("accepted"),
                is_error: false,
            })])),
            Arc::new(Message::user("another turn")),
        ]);
    }
    let mut handle = harness.spawn(agent).history(seed).execute().await.unwrap();
    let started = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.is_ok();
    let terminal_finished = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if event
                .as_any()
                .downcast_ref::<harness_core::ToolCallCompleted>()
                .is_some_and(|done| done.tool_use == "terminal")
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
    harness_testing::check_tool_pairing(&snapshot.messages).unwrap();
    let batch = if terminal_ok {
        assert_eq!(answer.tool_uses().len(), 2);
        &snapshot.messages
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
    let provider = ScriptedProvider::new(vec![Step::text("got it")]);
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new()));
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.calls(), 0, "nothing to answer yet");
    harness.send(&handle.address(), vec![Box::new(Text { text: "task".into() })]).await.unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "got it");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_with_only_instructions_waits_for_a_delivery() {
    let provider = ScriptedProvider::new(vec![Step::text("got it")]);
    let harness = Harness::builder().build();
    let agent =
        Agent::new(provider.clone(), Arc::new(Collaborative::new())).instructions("be brief");
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.calls(), 0, "instructions alone ask for nothing");
    harness.send(&handle.address(), vec![Box::new(Text { text: "task".into() })]).await.unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "got it");
    let roles: Vec<Role> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::System, Role::User]);
    harness.shutdown().await;
}
