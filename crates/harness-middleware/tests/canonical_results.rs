use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Json;
use harness_core::Message;
use harness_core::Request;
use harness_core::Tool;
use harness_core::ToolInvoke;
use harness_core::ToolResult;
use harness_core::json_content;
use harness_core::programmatic_value;
use harness_middleware::LowerBlocks;
use harness_middleware::OutputValidator;
use harness_middleware::ValidateOutput;
use harness_middleware::estimate_tokens;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

struct Accept;
#[async_trait]
impl OutputValidator for Accept {
    async fn validate(&self, _: &ToolInvoke, _: &Content) -> Result<(), String> {
        Ok(())
    }
}
struct Fixture(Value, Value);
#[async_trait]
impl Tool for Fixture {
    fn name(&self) -> &str {
        "fixture"
    }
    fn description(&self) -> &str {
        "schema fixture"
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn output_schema(&self) -> Option<Value> {
        Some(self.0.clone())
    }
    async fn call(&self, _: Value, _: Cx) -> harness_core::Result<Content> {
        if self.1 == json!({"empty":true}) { Ok(vec![]) } else { json_content(self.1.clone()) }
    }
}

#[tokio::test]
async fn schemas_validate_the_exact_programmatic_value_including_null_and_empty() {
    for (schema, value, success) in [
        (json!({"type":"null"}), Value::Null, true),
        (json!({"type":"null"}), json!({"empty":true}), false),
        (json!({"type":"object"}), Value::Null, false),
        (Value::Null, Value::Null, false),
        (json!({"type":"array","items":{"type":"integer"}}), json!([1, 2]), true),
    ] {
        let provider =
            ScriptedProvider::builder().tool_call("t", "fixture", json!({})).text("done").build();
        let journal = MemoryJournal::new();
        let h = Harness::builder()
            .journal(journal.clone())
            .layer_tool(Arc::new(ValidateOutput::new(Arc::new(Accept))))
            .build();
        let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat))
            .tool(Arc::new(Fixture(schema, value.clone())));
        h.spawn(agent).prompt("offline").execute().await.unwrap().join().await.unwrap();
        let requests = provider.requests();
        let result = requests[1].messages.last().unwrap().content[0]
            .as_any()
            .downcast_ref::<ToolResult>()
            .unwrap();
        assert_eq!(result.is_error, !success);
        if success {
            assert_eq!(programmatic_value(&result.content).unwrap(), value);
        }
        let serialized = serde_json::to_value(journal.records()).unwrap();
        assert!(!serialized.to_string().contains("\"structured\""));
        h.shutdown().await;
    }
}

#[derive(Serialize)]
struct Count {
    count: u64,
}
#[tokio::test]
async fn typed_adapter_returns_one_canonical_block_through_normal_dispatch() {
    let tool=harness_tools::JsonTool::new("count","typed",json!({"type":"object"}),|_:Value,_:Cx|async{Ok(Count{count:3})}).with_output_schema(json!({"type":"object","required":["count"],"properties":{"count":{"type":"integer"}},"additionalProperties":false}));
    let provider =
        ScriptedProvider::builder().tool_call("t", "count", json!({})).text("done").build();
    let h = Harness::builder().layer_tool(Arc::new(ValidateOutput::new(Arc::new(Accept)))).build();
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat)).tool(Arc::new(tool));
    h.spawn(agent).prompt("offline").execute().await.unwrap().join().await.unwrap();
    let req = provider.requests();
    let result =
        req[1].messages.last().unwrap().content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    assert_eq!(result.content.len(), 1);
    assert!(result.content[0].as_any().is::<Json>());
    assert_eq!(programmatic_value(&result.content).unwrap(), json!({"count":3}));
    h.shutdown().await;
}

#[test]
fn legacy_text_lowering_fails_closed_for_json_and_rolls_back_atomically() {
    for value in [Value::Null, json!({"sensitive":"fixture"}), json!([1, 2])] {
        let first = Arc::new(Message::user("first"));
        let last = Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: "t".into(),
            content: json_content(value.clone()).unwrap(),
            is_error: false,
        })]));
        let mut req = Request {
            messages: vec![first.clone(), last.clone()],
            tools: vec![],
            params: Default::default(),
        };
        let legacy = LowerBlocks::new(|block| {
            block
                .as_any()
                .is::<harness_core::Text>()
                .then(|| harness_core::text_content("redacted"))
        });
        assert!(legacy.apply(&mut req).is_err());
        assert!(Arc::ptr_eq(&req.messages[0], &first) && Arc::ptr_eq(&req.messages[1], &last));
        LowerBlocks::new(|block| block.as_any().is::<Json>().then(|| vec![block.clone_box()]))
            .apply(&mut req)
            .unwrap();
        let result = req.messages[1].content[0].as_any().downcast_ref::<ToolResult>().unwrap();
        assert_eq!(programmatic_value(&result.content).unwrap(), value);
    }
}

#[test]
fn token_estimate_counts_canonical_json_once() {
    let value = json!({"rows":"x".repeat(16000)});
    let message = Arc::new(Message::tool_results(vec![Box::new(ToolResult {
        id: "t".into(),
        content: json_content(value.clone()).unwrap(),
        is_error: false,
    })]));
    let estimate = estimate_tokens(&[message]);
    assert_eq!(estimate, value.to_string().chars().count().div_ceil(4));
}
