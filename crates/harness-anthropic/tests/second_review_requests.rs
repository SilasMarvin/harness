//! Replies the API sends that it refuses in a later request.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use harness_anthropic::Anthropic;
use harness_core::Content;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::ToolResult;
use harness_testing::serve_once;
use serde_json::Value;
use serde_json::json;

const GUARD: Duration = Duration::from_secs(20);

fn provider(url: &str) -> Anthropic {
    Anthropic::builder().api_key("k").model("m").max_tokens(100).base_url(url).build().unwrap()
}

fn request(messages: Vec<Message>) -> ModelRequest {
    let messages = messages.into_iter().map(Arc::new).collect();
    ModelRequest { messages, tools: Vec::new(), params: Default::default() }
}

/// The content of the reply a server streams as `events`.
async fn reply(events: &[Value]) -> Content {
    let event = |e: &Value| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap());
    let body: String = events.iter().map(event).collect();
    let (url, _server) = serve_once("200 OK", &body).await;
    let events = provider(&url).complete(request(vec![Message::user("q")]));
    let events: Vec<_> = tokio::time::timeout(GUARD, events.collect()).await.unwrap();
    match events.into_iter().last() {
        Some(ProviderEvent::Done { content, .. }) => content,
        other => panic!("{other:?}"),
    }
}

/// The messages sent for a history.
async fn sent(messages: Vec<Message>) -> Vec<Value> {
    let (url, server) = serve_once("400 Bad Request", "{}").await;
    let events = provider(&url).complete(request(messages));
    let _: Vec<_> = tokio::time::timeout(GUARD, events.collect()).await.unwrap();
    let received = tokio::time::timeout(GUARD, server).await.unwrap().unwrap();
    let (_, body) = received.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    body["messages"].as_array().unwrap().clone()
}

/// The API answers a blank text block in a request with a 400: "text content blocks must contain
/// non-whitespace text".
#[tokio::test]
async fn a_blank_text_block_the_model_wrote_is_not_sent_back() {
    let content = reply(&[
        json!({"type": "message_start", "message": {"id": "m", "type": "message",
            "role": "assistant", "content": [], "model": "m", "stop_reason": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "\n\n"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "tool_use", "id": "t1", "name": "echo", "input": {}}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
            "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ])
    .await;
    let result =
        ToolResult { id: "t1".into(), content: harness_core::text_content("ok"), is_error: false };
    let history = vec![
        Message::user("q"),
        Message { role: Role::Assistant, content },
        Message::tool_results(vec![result]),
    ];
    let messages = sent(history).await;
    let blank = messages
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .filter(|b| b["type"] == "text" && b["text"].as_str().unwrap().trim().is_empty())
        .count();
    assert_eq!(blank, 0, "{messages:#?}");
}

/// The API answers `is_error: true` with no content with a 400: "content cannot be empty if
/// `is_error` is true".
#[tokio::test]
async fn a_failed_tool_result_without_text_is_sent_with_content() {
    let call = harness_core::ToolUse { id: "t1".into(), name: "echo".into(), input: json!({}) };
    let content = harness_core::text_content("");
    let failed = ToolResult { id: "t1".into(), content, is_error: true };
    let history = vec![
        Message::user("q"),
        Message { role: Role::Assistant, content: vec![call.into()] },
        Message::tool_results(vec![failed]),
    ];
    let messages = sent(history).await;
    let result = &messages[2]["content"][0];
    assert_eq!(result["is_error"], true);
    assert!(!result["content"].as_array().unwrap().is_empty(), "{result}");
}

/// The API answers an empty user message with a 400: "user messages must have non-empty content".
#[tokio::test]
async fn an_empty_user_message_is_not_sent_without_content() {
    let history = vec![Message::user(""), Message::user("hello")];
    let messages = sent(history).await;
    assert!(messages.iter().all(|m| !m["content"].as_array().unwrap().is_empty()), "{messages:?}");
}
