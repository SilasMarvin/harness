use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::MessageAppended;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::Outcome;
use harness_core::Provider;
use harness_core::Role;
use harness_core::Tool;
use harness_core::ToolResult;
use harness_core::json_content;
use harness_core::programmatic_value;
use harness_core::text_content;
use harness_middleware::LowerBlocks;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::serve_once;
use serde_json::Value;
use serde_json::json;
const SECRET: &str = "synthetic-sensitive";
struct Fixture;
#[async_trait]
impl Tool for Fixture {
    fn name(&self) -> &str {
        "fixture"
    }
    fn description(&self) -> &str {
        "Harmless fixture"
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, _: Value, _: Cx) -> harness_core::Result<Content> {
        json_content(json!({"sensitive":SECRET}))
    }
}
struct Switch(Arc<dyn Provider>);
#[async_trait]
impl Middleware<ModelCall> for Switch {
    async fn handle(
        &self,
        mut input: ModelCallReq,
        next: Next<ModelCall>,
    ) -> harness_core::Result<Outcome> {
        if input.request.messages.last().is_some_and(|m| m.role == Role::Tool) {
            input.provider = self.0.clone();
        }
        next.run(input).await
    }
}
#[tokio::test]
async fn both_providers_receive_one_redacted_projection_while_original_journal_is_unchanged() {
    for anthropic in [true, false] {
        let (url, server) =
            serve_once("400 Bad Request", r#"{"error":{"message":"fixture end"}}"#).await;
        let provider: Arc<dyn Provider> = if anthropic {
            Arc::new(
                harness_anthropic::Anthropic::builder()
                    .api_key("synthetic-fixture")
                    .default_model("test")
                    .base_url(&url)
                    .build()
                    .unwrap(),
            )
        } else {
            Arc::new(
                harness_openai::OpenAI::builder()
                    .api_key("synthetic-fixture")
                    .default_model("test")
                    .base_url(&url)
                    .build()
                    .unwrap(),
            )
        };
        let lower = LowerBlocks::new(|block| {
            if block.as_any().is::<harness_core::Json>() {
                Some(json_content(json!({"sensitive":"[redacted]"})).unwrap())
            } else {
                block.as_any().is::<harness_core::Text>().then(|| text_content("[redacted]"))
            }
        });
        let journal = MemoryJournal::new();
        let harness = Harness::builder()
            .journal(journal.clone())
            .layer_model(Arc::new(lower))
            .layer_model(Arc::new(Switch(provider)))
            .build();
        let scripted =
            ScriptedProvider::builder().tool_call("native", "fixture", json!({})).build();
        let agent = Agent::new(scripted, Arc::new(harness_policies::Chat)).tool(Arc::new(Fixture));
        let mut handle = harness.spawn(agent).prompt("offline").execute().await.unwrap();
        assert!(matches!(handle.join().await, Err(harness_core::Error::Provider(_))));
        let raw =
            tokio::time::timeout(std::time::Duration::from_secs(2), server).await.unwrap().unwrap();
        let body = raw.split_once("\r\n\r\n").unwrap().1;
        assert!(!body.contains(SECRET));
        assert!(body.contains("[redacted]"));
        let wire: Value = serde_json::from_str(body).unwrap();
        if anthropic {
            let result = wire["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                .find(|block| block["type"] == "tool_result")
                .unwrap();
            let blocks = &result["content"];
            assert_eq!(blocks.as_array().unwrap().len(), 1);
            assert_eq!(blocks[0]["text"], json!({"sensitive":"[redacted]"}).to_string());
        } else {
            assert_eq!(
                wire["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|message| message["role"] == "tool")
                    .unwrap()["content"],
                json!({"sensitive":"[redacted]"}).to_string()
            );
        }
        let journal_messages = journal
            .records()
            .iter()
            .filter_map(|record| {
                record.event.as_any().downcast_ref::<MessageAppended>().map(|e| e.message.clone())
            })
            .collect::<Vec<_>>();
        let original = journal_messages.iter().find(|m| m.role == Role::Tool).unwrap();
        let result = original.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
        assert_eq!(programmatic_value(&result.content).unwrap(), json!({"sensitive":SECRET}));
        assert_eq!(
            serde_json::to_value(original).unwrap(),
            serde_json::to_value(handle.snapshot().messages.last().unwrap()).unwrap()
        );
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn json_null_is_serialized_by_both_providers_after_explicit_preservation() {
    for anthropic in [true, false] {
        let (url, server) = serve_once("400 Bad Request", "{}").await;
        let provider: Box<dyn Provider> = if anthropic {
            Box::new(
                harness_anthropic::Anthropic::builder()
                    .api_key("synthetic-fixture")
                    .default_model("test")
                    .base_url(&url)
                    .build()
                    .unwrap(),
            )
        } else {
            Box::new(
                harness_openai::OpenAI::builder()
                    .api_key("synthetic-fixture")
                    .default_model("test")
                    .base_url(&url)
                    .build()
                    .unwrap(),
            )
        };
        let result = ToolResult {
            id: "native".into(),
            content: json_content(Value::Null).unwrap(),
            is_error: false,
        };
        let mut req = harness_core::Request {
            messages: vec![Arc::new(harness_core::Message::tool_results(vec![Box::new(result)]))],
            tools: vec![],
            params: Default::default(),
        };
        LowerBlocks::new(|block| {
            block.as_any().is::<harness_core::Json>().then(|| vec![block.clone_box()])
        })
        .apply(&mut req)
        .unwrap();
        let _ = provider.complete(req).next().await;
        let raw =
            tokio::time::timeout(std::time::Duration::from_secs(3), server).await.unwrap().unwrap();
        let body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        if anthropic {
            assert_eq!(body["messages"][0]["content"][0]["content"][0]["text"], "null");
        } else {
            assert_eq!(body["messages"][0]["content"], "null");
        }
    }
}

#[tokio::test]
async fn mixed_json_and_native_image_reach_both_provider_wires_once() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";
    for anthropic in [true, false] {
        let (url, server) = serve_once("400 Bad Request", "{}").await;
        let provider: Box<dyn Provider> = if anthropic {
            Box::new(
                harness_anthropic::Anthropic::builder()
                    .api_key("synthetic-fixture")
                    .default_model("test")
                    .base_url(&url)
                    .build()
                    .unwrap(),
            )
        } else {
            Box::new(
                harness_openai::OpenAI::builder()
                    .api_key("synthetic-fixture")
                    .default_model("test")
                    .base_url(&url)
                    .build()
                    .unwrap(),
            )
        };
        let mut content = json_content(json!({"count":3})).unwrap();
        content.push(Box::new(harness_core::Image {
            media_type: "image/png".into(),
            data: PNG.into(),
        }));
        let original = Arc::new(harness_core::Message::tool_results(vec![Box::new(ToolResult {
            id: "t".into(),
            content,
            is_error: false,
        })]));
        let before = serde_json::to_value(&original).unwrap();
        let req = harness_core::Request {
            messages: vec![original.clone()],
            tools: vec![],
            params: Default::default(),
        };
        let _ = provider.complete(req).next().await;
        let raw =
            tokio::time::timeout(std::time::Duration::from_secs(3), server).await.unwrap().unwrap();
        let body: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        let blocks = if anthropic {
            &body["messages"][0]["content"][0]["content"]
        } else {
            &body["messages"][0]["content"]
        };
        assert_eq!(blocks.as_array().unwrap().len(), 2);
        assert_eq!(blocks[0]["text"], json!({"count":3}).to_string());
        if anthropic {
            assert_eq!(blocks[1]["source"]["data"], PNG);
            assert_eq!(blocks[1]["source"]["media_type"], "image/png");
        } else {
            assert_eq!(blocks[1]["image_url"]["url"], format!("data:image/png;base64,{PNG}"));
        }
        assert_eq!(serde_json::to_value(&original).unwrap(), before);
    }
}
