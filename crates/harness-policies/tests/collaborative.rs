use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Address;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Signal;
use harness_core::Text;
use harness_core::Tool;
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
impl Tool for InterruptSelf {
    fn name(&self) -> &str {
        "interrupt_self"
    }
    fn description(&self) -> &str {
        "Send an interrupt to the calling agent."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _input: Value, _cx: Cx) -> harness_core::Result<Content> {
        self.addr.send(Signal::Interrupt).await?;
        Ok(vec![Box::new(Text { text: "interrupt sent".into() })])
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
    let mut handle = harness.spawn(agent).history(seed).inbox(mailbox).execute().await.unwrap();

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
    let mut handle = harness.spawn(agent).prompt("go").inbox(mailbox).execute().await.unwrap();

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
    let mut handle = harness.spawn(agent).prompt("go").inbox(mailbox).execute().await.unwrap();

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
impl Tool for Submit {
    fn name(&self) -> &str {
        "submit"
    }
    fn description(&self) -> &str {
        "Submit the answer."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, input: Value, _cx: Cx) -> harness_core::Result<Content> {
        if input["ok"] == json!(true) {
            Ok(vec![Box::new(Text { text: "accepted".into() })])
        } else {
            Err(harness_core::Error::Tool("rejected".into()))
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
