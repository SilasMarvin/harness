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
    let mailbox = harness.mailbox().unwrap();
    mailbox.address().send(Signal::Interrupt).await.unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new()));
    let seed = vec![Arc::new(Message::user("hi")), Arc::new(Message::assistant("earlier"))];
    let handle = harness.spawn(agent).history(seed).inbox(mailbox).execute().await.unwrap();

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
    let mailbox = harness.mailbox().unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new()))
        .tool(Arc::new(InterruptSelf { addr: mailbox.address() }));
    let handle = harness.spawn(agent).prompt("go").inbox(mailbox).execute().await.unwrap();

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
    let mailbox = harness.mailbox().unwrap();
    harness
        .send(&mailbox.address(), vec![Box::new(Text { text: "from peer".into() })])
        .await
        .unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new()))
        .tool(Arc::new(InterruptSelf { addr: mailbox.address() }));
    let handle = harness.spawn(agent).prompt("go").inbox(mailbox).execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish on interrupt")
        .unwrap();
    let request = &provider.requests()[0];
    let texts: Vec<String> = request.messages.iter().map(|m| m.text()).collect();
    assert_eq!(texts, vec!["go", "from peer"]);
    harness.shutdown().await;
}
