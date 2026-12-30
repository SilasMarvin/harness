//! What the provider sends, against what the Messages API takes.

use std::sync::Arc;

use futures::StreamExt;
use harness_anthropic::Anthropic;
use harness_core::Block;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_testing::serve_once;
use serde_json::Value;
use serde_json::json;

/// The API takes tool use ids matching `^[a-zA-Z0-9_-]+$`. Servers behind the OpenAI API give
/// others, such as `functions.echo:0`, and a history with one is valid. The request must carry an
/// id the API takes, the same one in the call and its result, or fail before it is sent.
#[tokio::test]
async fn a_tool_use_id_the_api_does_not_take_is_not_sent() {
    let id = "functions.echo:0".to_string();
    let call = ToolUse { id: id.clone(), name: "echo".into(), input: json!({"text": "hi"}) };
    let result = ToolResult { id, content: vec![Block::text("hi")], is_error: false };
    let request = ModelRequest {
        messages: vec![
            Arc::new(Message::user("Say hi.")),
            Arc::new(Message::new(Role::Assistant, vec![Block::ToolUse(call)])),
            Arc::new(Message::tool_results(vec![result])),
        ],
        tools: Vec::new(),
        params: ModelParams::new(),
    };
    let (url, server) = serve_once("400 Bad Request", "{}").await;
    let builder = Anthropic::builder().api_key("key").base_url(url).model("claude");
    let provider = builder.max_tokens(100).build().unwrap();
    let events: Vec<ProviderEvent> = provider.complete(request).collect().await;
    let last = events.last().unwrap();
    if matches!(last, ProviderEvent::Error(e) if e.kind == ProviderErrorKind::Unsupported) {
        return;
    }
    let sent = server.await.unwrap();
    let (_, body) = sent.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    let called = body["messages"][1]["content"][0]["id"].as_str().unwrap();
    assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], called);
    let taken = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    assert!(called.chars().all(taken), "sent {called:?}");
}
