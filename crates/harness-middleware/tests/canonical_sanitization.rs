use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Tool;
use harness_core::ToolCall;
use harness_core::ToolCallCompleted;
use harness_core::ToolInvoke;
use harness_core::ToolResult;
use harness_core::json_content;
use harness_core::programmatic_value;
use harness_middleware::OutputValidator;
use harness_middleware::ValidateOutput;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use serde_json::Value;
use serde_json::json;
const SECRET: &str = "synthetic-sensitive";
fn schema() -> Value {
    json!({"type":"object","required":["sensitive"],"properties":{"sensitive":{"type":"string"}},"additionalProperties":false})
}
struct Native;
#[async_trait]
impl Tool for Native {
    fn name(&self) -> &str {
        "native"
    }
    fn description(&self) -> &str {
        "Harmless fixture"
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn output_schema(&self) -> Option<Value> {
        Some(schema())
    }
    async fn call(&self, _: Value, _: Cx) -> harness_core::Result<Content> {
        json_content(json!({"sensitive":SECRET}))
    }
}
struct Driver(Arc<Mutex<Option<Value>>>);
#[async_trait]
impl Tool for Driver {
    fn name(&self) -> &str {
        "driver"
    }
    fn description(&self) -> &str {
        "Programmatic nested call fixture"
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn output_schema(&self) -> Option<Value> {
        Some(schema())
    }
    async fn call(&self, _: Value, cx: Cx) -> harness_core::Result<Content> {
        let output = cx.invoke_tool("native", json!({})).await?;
        *self.0.lock().unwrap() = Some(programmatic_value(&output)?);
        Ok(output)
    }
}
struct Sanitize;
#[async_trait]
impl Middleware<ToolCall> for Sanitize {
    async fn handle(
        &self,
        input: ToolInvoke,
        next: Next<ToolCall>,
    ) -> harness_core::Result<Content> {
        let name = input.name.clone();
        let mut output = next.run(input).await?;
        if name == "native" {
            output = json_content(json!({"sensitive":"[redacted]"}))?;
        }
        Ok(output)
    }
}
struct Inspect;
#[async_trait]
impl OutputValidator for Inspect {
    async fn validate(&self, _: &ToolInvoke, output: &Content) -> Result<(), String> {
        if serde_json::to_string(output).unwrap().contains(SECRET) {
            Err("sensitive output rejected".into())
        } else {
            Ok(())
        }
    }
}
#[tokio::test]
async fn tool_sanitization_is_consistent_before_programmatic_return_telemetry_and_journal() {
    let programmatic = Arc::new(Mutex::new(None));
    let journal = MemoryJournal::new();
    let config = harness_core::RuntimeConfig {
        max_tool_concurrency: std::num::NonZeroUsize::new(1).unwrap(),
        ..Default::default()
    };
    let h = Harness::builder()
        .config(config)
        .journal(journal.clone())
        .layer_tool(Arc::new(ValidateOutput::new(Arc::new(Inspect))))
        .layer_tool(Arc::new(Sanitize))
        .build();
    let rx = h.subscribe();
    let provider =
        ScriptedProvider::builder().tool_call("outer", "driver", json!({})).text("done").build();
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat))
        .tool(Arc::new(Native))
        .tool(Arc::new(Driver(programmatic.clone())));
    h.spawn(agent).prompt("offline").execute().await.unwrap().join().await.unwrap();
    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(2)).await;
    let expected = json!({"sensitive":"[redacted]"});
    let seen = programmatic.lock().unwrap().clone().unwrap();
    assert_eq!(seen, expected);
    let completed =
        events.iter().find_map(|e| e.as_any().downcast_ref::<ToolCallCompleted>()).unwrap();
    assert_eq!(completed.name, "driver");
    assert_eq!(programmatic_value(&completed.content).unwrap(), expected);
    let requests = provider.requests();
    let paired = requests[1].messages.last().unwrap().content[0]
        .as_any()
        .downcast_ref::<ToolResult>()
        .unwrap();
    assert_eq!(programmatic_value(&paired.content).unwrap(), expected);
    assert!(!serde_json::to_string(&journal.records()).unwrap().contains(SECRET));
    assert!(!serde_json::to_string(&events).unwrap().contains(SECRET));
    assert!(!seen.to_string().contains(SECRET));
    h.shutdown().await;
}

#[tokio::test]
async fn model_redaction_changes_the_request_without_changing_canonical_history() {
    let journal = MemoryJournal::new();
    let provider =
        ScriptedProvider::builder().tool_call("t", "native", json!({})).text("done").build();
    let lower = harness_middleware::LowerBlocks::new(|block| {
        block
            .as_any()
            .is::<harness_core::Json>()
            .then(|| json_content(json!({"sensitive":"[redacted]"})).unwrap())
    });
    let harness = Harness::builder().journal(journal.clone()).layer_model(Arc::new(lower)).build();
    let mut handle = harness
        .spawn(
            Agent::new(provider.clone(), Arc::new(harness_policies::Chat)).tool(Arc::new(Native)),
        )
        .prompt("offline")
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
    let requests = provider.requests();
    let projected = &requests[1].messages.last().unwrap().content[0];
    let result = projected.as_any().downcast_ref::<ToolResult>().unwrap();
    assert_eq!(programmatic_value(&result.content).unwrap(), json!({"sensitive":"[redacted]"}));
    let history = harness_core::project(journal.records());
    let original = history
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|block| block.as_any().downcast_ref::<ToolResult>())
        .unwrap();
    assert_eq!(programmatic_value(&original.content).unwrap(), json!({"sensitive":SECRET}));
    assert_eq!(
        serde_json::to_value(&history).unwrap(),
        serde_json::to_value(&handle.snapshot().messages).unwrap()
    );
}
