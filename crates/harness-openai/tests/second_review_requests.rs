//! History the API's reference does not allow, sent all the same.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use harness_core::Block;
use harness_core::Content;
use harness_core::Image;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_openai::OpenAI;
use harness_testing::serve_once;
use serde_json::Value;
use serde_json::json;

const GUARD: Duration = Duration::from_secs(20);

fn provider(url: &str) -> OpenAI {
    OpenAI::builder().api_key("k").model("m").base_url(url).build().unwrap()
}

fn request(messages: Vec<Message>) -> ModelRequest {
    let messages = messages.into_iter().map(Arc::new).collect();
    ModelRequest { messages, tools: Vec::new(), params: Default::default() }
}

/// The content of the reply a server streams as `chunks`.
async fn reply(chunks: &[Value]) -> Content {
    let mut body: String = chunks.iter().map(|chunk| format!("data: {chunk}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    let (url, _server) = serve_once("200 OK", &body).await;
    let events = provider(&url).complete(request(vec![Message::user("q")]));
    let events: Vec<_> = tokio::time::timeout(GUARD, events.collect()).await.unwrap();
    match events.into_iter().last() {
        Some(ProviderEvent::Done { content, .. }) => content,
        other => panic!("{other:?}"),
    }
}

/// The messages sent for a history, or `None` if the provider refused it.
async fn sent(messages: Vec<Message>) -> Option<Vec<Value>> {
    let (url, server) = serve_once("400 Bad Request", "{}").await;
    let events = provider(&url).complete(request(messages));
    let _: Vec<_> = tokio::time::timeout(GUARD, events.collect()).await.unwrap();
    let received = tokio::time::timeout(Duration::from_secs(1), server).await.ok()?.unwrap();
    let (_, body) = received.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    Some(body["messages"].as_array().unwrap().clone())
}

/// `content` is "Required unless `tool_calls` or `function_call` is specified".
#[tokio::test]
async fn a_reply_cut_off_while_reasoning_is_not_sent_back_without_content() {
    let chunk = |delta: Value, finish: Value| json!({"id": "x", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    let content = reply(&[
        chunk(json!({"role": "assistant", "reasoning_content": "Let me think"}), json!(null)),
        chunk(json!({}), json!("length")),
    ])
    .await;
    let history = vec![
        Message::user("q"),
        Message { role: Role::Assistant, content },
        Message::user("go on"),
    ];
    let Some(messages) = sent(history).await else { return };
    let invalid: Vec<_> = messages
        .iter()
        .filter(|m| m["role"] == "assistant" && m["content"].is_null() && m["tool_calls"].is_null())
        .collect();
    assert!(invalid.is_empty(), "{invalid:?}");
}

/// "For tool messages, only type `text` is supported."
#[tokio::test]
async fn an_image_in_a_tool_result_is_not_sent_in_a_tool_message() {
    let call = ToolUse { id: "c1".into(), name: "read_file".into(), input: json!({}) };
    let image = Image { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() };
    let result =
        ToolResult { id: "c1".into(), content: vec![Block::Image(image)], is_error: false };
    let history = vec![
        Message::user("look"),
        Message { role: Role::Assistant, content: vec![Block::ToolUse(call)] },
        Message::tool_results(vec![result]),
    ];
    let Some(messages) = sent(history).await else { return };
    let tool = messages.iter().find(|m| m["role"] == "tool").unwrap();
    let parts = tool["content"].as_array().cloned().unwrap_or_default();
    assert!(parts.iter().all(|part| part["type"] == "text"), "{tool}");
}
