//! Tests for the OpenAI provider.
//!
//! - Round-trip the wire types through serde (Request, Message, ContentPart, ...).
//! - Drive the streaming assembler with a canned sequence of SSE chunks.
//! - Round-trip the provider-agnostic `ModelRequest` → `wire::Request` via `build_wire`.

use std::sync::Arc;

use futures::FutureExt;
use futures::stream::StreamExt;
use futures::stream::{self};
use harness_core::Block;
use harness_core::Delta;
use harness_core::Document;
use harness_core::Effort;
use harness_core::Image;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::Source;
use harness_core::Thinking;
use harness_core::ToolChoice;
use harness_core::ToolErrorKind;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_provider_http::Reader;
use serde_json::json;

use crate::OpenAI;
use crate::ReasoningField;
use crate::streaming::Reply;
use crate::wire::AssistantContent;
use crate::wire::ContentPart;
use crate::wire::ImageUrlRef;
use crate::wire::Mode;
use crate::wire::Named;
use crate::wire::NamedFunction;
use crate::wire::NamedKind;
use crate::wire::StreamChunk;
use crate::wire::Tool;
use crate::wire::ToolCall;
use crate::wire::ToolCallFunction;
use crate::wire::ToolCallKind;
use crate::wire::ToolContent;
use crate::wire::ToolFunction;
use crate::wire::ToolKind;
use crate::wire::{self};

fn provider() -> OpenAI {
    OpenAI::builder().api_key("test").model("gpt-test").build().unwrap()
}

fn provider_with_tool_result_images() -> OpenAI {
    let builder = OpenAI::builder().api_key("test").model("gpt-test");
    builder.tool_result_images(true).build().unwrap()
}

fn provider_at(url: &str) -> OpenAI {
    OpenAI::builder().api_key("test").model("gpt-test").base_url(url).build().unwrap()
}

#[test]
fn model_is_the_builders() {
    use harness_core::Provider;
    assert_eq!(provider().model(), "gpt-test");
}

fn request(messages: Vec<Arc<Message>>) -> ModelRequest {
    ModelRequest {
        messages,
        tools: vec![ToolSpec {
            name: "echo".into(),
            description: "Echo the input.".into(),
            input_schema: json!({"type": "object"}),
        }],
        params: ModelParams::default(),
    }
}

fn sse(data: &str) -> String {
    data.to_string()
}

/// Every `Delta::ToolInput` in `events`, as (tool use, name, json).
fn tool_input_deltas(events: &[ProviderEvent]) -> Vec<(String, String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::Delta(Delta::ToolInput { tool_use, name, json }) => {
                Some((tool_use.clone(), name.clone(), json.clone()))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn tool_input_deltas_skip_empty_fragments() {
    let events = vec![
        sse(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t","function":{"name":"echo","arguments":""}}]}}]}"#,
        ),
        sse(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
        ),
        sse("[DONE]"),
    ];
    let received: Vec<_> = assemble(events).collect().await;
    assert_eq!(tool_input_deltas(&received), [("t".into(), "echo".into(), "{}".into())]);
    assert!(matches!(received.last(), Some(ProviderEvent::Done { .. })));
}

#[tokio::test]
async fn tool_input_that_arrives_before_the_name_streams_once_the_name_is_known() {
    let events = vec![
        sse(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t","function":{"arguments":"{\"te"}}]}}]}"#,
        ),
        sse(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"echo","arguments":"xt\":1}"}}]},"finish_reason":"tool_calls"}]}"#,
        ),
        sse("[DONE]"),
    ];
    let received: Vec<_> = assemble(events).collect().await;
    assert_eq!(tool_input_deltas(&received), [("t".into(), "echo".into(), r#"{"text":1}"#.into())]);
}

#[tokio::test]
async fn tool_input_that_arrives_before_the_id_streams_once_the_id_is_known() {
    let events = vec![
        sse(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"echo","arguments":"{\"te"}}]}}]}"#,
        ),
        sse(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t","function":{"arguments":"xt\":1}"}}]},"finish_reason":"tool_calls"}]}"#,
        ),
        sse("[DONE]"),
    ];
    let received: Vec<_> = assemble(events).collect().await;
    assert_eq!(tool_input_deltas(&received), [("t".into(), "echo".into(), r#"{"text":1}"#.into())]);
}

/// What the provider reads from a response whose events hold `events`.
fn assemble(events: Vec<String>) -> stream::Iter<std::vec::IntoIter<ProviderEvent>> {
    let mut reader = Reader::new(Reply::default());
    let mut out = Vec::new();
    for data in events {
        out.extend(reader.feed(format!("data: {data}\n\n").as_bytes()));
    }
    out.extend(reader.end());
    stream::iter(out)
}

#[test]
fn message_role_tagged_round_trip() {
    let m = wire::Message::User { content: vec![ContentPart::Text { text: "hi".into() }] };
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["role"], "user");
    assert_eq!(v["content"][0]["type"], "text");
    assert_eq!(v["content"][0]["text"], "hi");
    let back: wire::Message = serde_json::from_value(v).unwrap();
    assert_eq!(back, m);
}

#[test]
fn message_assistant_with_tool_calls_emits_null_content() {
    let m = wire::Message::Assistant {
        content: AssistantContent::Null,
        reasoning_content: None,
        reasoning: None,
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            kind: ToolCallKind::Function,
            function: ToolCallFunction { name: "echo".into(), arguments: "{\"x\":1}".into() },
        }],
    };
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["role"], "assistant");
    assert!(v["content"].is_null());
    assert_eq!(v["tool_calls"][0]["id"], "c1");
    assert_eq!(v["tool_calls"][0]["type"], "function");
    assert_eq!(v["tool_calls"][0]["function"]["name"], "echo");
    assert_eq!(v["tool_calls"][0]["function"]["arguments"], "{\"x\":1}");
    let back: wire::Message = serde_json::from_value(v).unwrap();
    assert_eq!(back, m);
}

#[test]
fn message_tool_string_content_serializes_as_string() {
    let m = wire::Message::Tool {
        tool_call_id: "c1".into(),
        content: ToolContent::Text("echoed".into()),
    };
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["role"], "tool");
    assert_eq!(v["tool_call_id"], "c1");
    assert!(v["content"].is_string());
    assert_eq!(v["content"], "echoed");
    let back: wire::Message = serde_json::from_value(v).unwrap();
    assert_eq!(back, m);
}

#[test]
fn message_tool_array_content_serializes_as_array() {
    let m = wire::Message::Tool {
        tool_call_id: "c1".into(),
        content: ToolContent::Parts(vec![
            ContentPart::Text { text: "see image".into() },
            ContentPart::ImageUrl {
                image_url: ImageUrlRef { url: "data:image/png;base64,AAAA".into() },
            },
        ]),
    };
    let v = serde_json::to_value(&m).unwrap();
    let content = v["content"].as_array().expect("content is array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    let back: wire::Message = serde_json::from_value(v).unwrap();
    assert_eq!(back, m);
}

#[test]
fn tool_choice_serializes_both_forms() {
    let req = wire::Request {
        model: "gpt".into(),
        messages: vec![],
        tools: vec![],
        stream: true,
        stream_options: Some(wire::StreamOptions { include_usage: true }),
        temperature: None,
        max_completion_tokens: None,
        tool_choice: Some(wire::ToolChoice::Mode(Mode::Required)),
        stop: vec![],
        extra: Default::default(),
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["tool_choice"], "required");

    let req = wire::Request {
        tool_choice: Some(wire::ToolChoice::Named(Named {
            kind: NamedKind::Function,
            function: NamedFunction { name: "search".into() },
        })),
        ..req
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["tool_choice"]["type"], "function");
    assert_eq!(v["tool_choice"]["function"]["name"], "search");
}

#[test]
fn tool_serializes_as_function_wrapper() {
    let tool = Tool {
        kind: ToolKind::Function,
        function: ToolFunction {
            name: "echo".into(),
            description: "echoes input".into(),
            parameters: json!({"type": "object"}),
        },
    };
    let v = serde_json::to_value(&tool).unwrap();
    assert_eq!(v["type"], "function");
    assert_eq!(v["function"]["name"], "echo");
    assert_eq!(v["function"]["description"], "echoes input");
    assert_eq!(v["function"]["parameters"]["type"], "object");
    let back: Tool = serde_json::from_value(v).unwrap();
    assert_eq!(back, tool);
}

#[test]
fn stream_chunk_round_trip() {
    let chunk = StreamChunk {
        id: "chatcmpl-1".into(),
        object: "chat.completion.chunk".into(),
        created: 1_700_000_000,
        model: "gpt-test".into(),
        choices: vec![],
        usage: None,
        error: None,
    };
    let v = serde_json::to_value(&chunk).unwrap();
    let back: StreamChunk = serde_json::from_value(v).unwrap();
    assert_eq!(back.id, chunk.id);
    assert_eq!(back.choices.len(), 0);
}

#[test]
fn user_and_assistant_messages_emit_one_object_each() {
    let p = provider();
    let req = request(vec![Arc::new(Message::user("hi")), Arc::new(Message::assistant("hello"))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let msgs = v["messages"].as_array().expect("messages is array");
    assert_eq!(msgs.len(), 2);
    for entry in msgs {
        assert!(entry.is_object(), "each entry must be an object, got {entry}");
        assert!(entry.get("role").is_some());
    }
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
}

#[test]
fn single_tool_result_message_emits_one_flat_object() {
    let p = provider();
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![Block::text("echoed: ping")],
        is_error: false,
        error_kind: None,
    };
    let req = request(vec![Arc::new(Message::new(Role::Tool, vec![Block::ToolResult(tr)]))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let msgs = v["messages"].as_array().expect("messages is array");
    assert_eq!(msgs.len(), 1);
    let entry = &msgs[0];
    assert!(entry.is_object());
    assert_eq!(entry["role"], "tool");
    assert_eq!(entry["tool_call_id"], "c1");
    assert!(entry["content"].is_string());
    assert_eq!(entry["content"], "echoed: ping");
}

#[test]
fn the_kind_of_a_failed_call_is_not_sent() {
    let sent = |error_kind| {
        let content = vec![Block::text("boom")];
        let result = ToolResult { id: "c1".into(), content, is_error: true, error_kind };
        let request = request(vec![Arc::new(Message::tool_results(vec![result]))]);
        serde_json::to_string(&provider().build_wire(&request).unwrap()).unwrap()
    };
    let plain = sent(None);
    for kind in [ToolErrorKind::Cancelled, ToolErrorKind::Other("declined".into())] {
        assert_eq!(sent(Some(kind)), plain);
    }
}

#[test]
fn multi_tool_result_message_emits_one_object_per_result() {
    let p = provider();
    let t1 = ToolResult {
        id: "a".into(),
        content: vec![Block::text("first")],
        is_error: false,
        error_kind: None,
    };
    let t2 = ToolResult {
        id: "b".into(),
        content: vec![Block::text("second")],
        is_error: true,
        error_kind: None,
    };
    let req = request(vec![Arc::new(Message::new(
        Role::Tool,
        vec![Block::ToolResult(t1), Block::ToolResult(t2)],
    ))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let msgs = v["messages"].as_array().expect("messages is array");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0]["role"], "tool");
    assert_eq!(msgs[0]["tool_call_id"], "a");
    assert_eq!(msgs[1]["role"], "tool");
    assert_eq!(msgs[1]["tool_call_id"], "b");
    assert_eq!(msgs[1]["content"], "Error: second");
}

#[test]
fn assistant_tool_use_splits_content_and_tool_calls() {
    let p = provider();
    let tu = ToolUse { id: "c1".into(), name: "echo".into(), input: json!({"text": "ping"}) };
    let req = request(vec![Arc::new(Message::new(Role::Assistant, vec![Block::ToolUse(tu)]))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let entry = &v["messages"][0];
    assert_eq!(entry["role"], "assistant");
    assert!(
        entry["content"].is_null(),
        "assistant with only tool_calls must have content=null, got: {entry}"
    );
    let tcs = entry["tool_calls"].as_array().expect("tool_calls is array");
    assert_eq!(tcs.len(), 1);
    assert_eq!(tcs[0]["id"], "c1");
    assert_eq!(tcs[0]["type"], "function");
    assert_eq!(tcs[0]["function"]["name"], "echo");
    assert_eq!(tcs[0]["function"]["arguments"], "{\"text\":\"ping\"}");
}

#[test]
fn assistant_text_with_no_tool_calls_keeps_content_only() {
    let p = provider();
    let req = request(vec![Arc::new(Message::assistant("hello"))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let entry = &v["messages"][0];
    assert_eq!(entry["role"], "assistant");
    assert!(
        entry.get("tool_calls").is_none(),
        "assistant with only text must NOT have a tool_calls field"
    );
    let content = entry["content"].as_array().expect("content is array");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "hello");
}

#[test]
fn assistant_thinking_is_sent_as_reasoning_content() {
    let p = provider();
    let req = request(vec![message(
        Role::Assistant,
        vec![
            Block::Thinking(Thinking { text: "First, ".into(), ..Default::default() }),
            Block::Thinking(Thinking { text: "check the weather.".into(), ..Default::default() }),
            Block::text("Checking."),
            Block::ToolUse(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({}) }),
        ],
    )]);
    let v = serde_json::to_value(p.build_wire(&req).unwrap()).unwrap();
    let entry = &v["messages"][0];
    assert_eq!(entry["role"], "assistant");
    assert_eq!(entry["reasoning_content"], "First, check the weather.");
    assert_eq!(entry["content"], json!([{"type": "text", "text": "Checking."}]));
    assert_eq!(entry["tool_calls"][0]["id"], "c1");
}

#[test]
fn reasoning_is_sent_in_the_one_field_that_is_set() {
    let builder = || OpenAI::builder().api_key("test-key").model("test-model");
    let thinking = Block::Thinking(Thinking { text: "hm".into(), ..Default::default() });
    let req = request(vec![message(Role::Assistant, vec![thinking, Block::text("Yes.")])]);
    for (provider, field, other) in [
        (builder(), "reasoning_content", "reasoning"),
        (builder().reasoning_field(ReasoningField::Reasoning), "reasoning", "reasoning_content"),
    ] {
        let sent = serde_json::to_value(provider.build().unwrap().build_wire(&req).unwrap());
        let message = &sent.unwrap()["messages"][0];
        assert_eq!(message[field], "hm");
        assert!(message.get(other).is_none(), "{message}");
    }
}

/// The API's content parts for an assistant message are `text` and `refusal`.
#[test]
fn an_image_in_an_assistant_message_is_unsupported() {
    let image = Block::Image(Image::new(Source::Inline {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    }));
    let drew = message(Role::Assistant, vec![Block::text("Drawn."), image]);
    assert_unsupported(vec![drew], "`image` block in a assistant message");
}

#[test]
fn assistant_without_thinking_omits_reasoning_content() {
    let req = request(vec![Arc::new(Message::assistant("hello"))]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert!(v["messages"][0].get("reasoning_content").is_none());
}

#[test]
fn user_image_emits_image_url_data_block() {
    let p = provider();
    let req = request(vec![Arc::new(Message::new(
        Role::User,
        vec![
            Block::text("what is in this image?"),
            Block::Image(Image::new(Source::Inline {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            })),
        ],
    ))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let entry = &v["messages"][0];
    let content = entry["content"].as_array().expect("content is array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "what is in this image?");
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,AAAA");
}

#[test]
fn text_only_tool_result_keeps_string_content() {
    let p = provider();
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![Block::text("echoed: ping")],
        is_error: false,
        error_kind: None,
    };
    let req = request(vec![Arc::new(Message::new(Role::Tool, vec![Block::ToolResult(tr)]))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let entry = &v["messages"][0];
    assert!(entry["content"].is_string(), "text-only tool content must be a string");
    assert_eq!(entry["content"], "echoed: ping");
}

#[test]
fn json_tool_result_is_sent_as_its_json_text() {
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![harness_core::Block::Json(harness_core::Json {
            value: serde_json::json!({"sum": 5}),
        })],
        is_error: false,
        error_kind: None,
    };
    let req = request(vec![Arc::new(Message::new(Role::Tool, vec![Block::ToolResult(tr)]))]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["content"], r#"{"sum":5}"#);
}

#[test]
fn multimodal_tool_result_emits_array_content() {
    let p = provider_with_tool_result_images();
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![
            Block::text("see attached"),
            Block::Image(Image::new(Source::Inline {
                media_type: "image/png".into(),
                data: "BBBB".into(),
            })),
        ],
        is_error: false,
        error_kind: None,
    };
    let req = request(vec![Arc::new(Message::new(Role::Tool, vec![Block::ToolResult(tr)]))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let entry = &v["messages"][0];
    let content = entry["content"].as_array().expect("image-bearing tool content must be an array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "see attached");
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,BBBB");
}

#[test]
fn tool_choice_auto_sends_no_tool_choice() {
    let req = ModelRequest {
        messages: vec![],
        tools: vec![ToolSpec {
            name: "search".into(),
            description: "Search the web.".into(),
            input_schema: json!({"type": "object"}),
        }],
        params: ModelParams { tool_choice: ToolChoice::Auto, ..ModelParams::default() },
    };
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert!(v.get("tool_choice").is_none(), "{v}");
}

#[test]
fn tool_choice_required_serializes_as_required() {
    let p = provider();
    let req = ModelRequest {
        messages: vec![],
        tools: vec![],
        params: ModelParams { tool_choice: ToolChoice::Required, ..ModelParams::default() },
    };
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["tool_choice"], "required");
}

/// The API answers a `tool_choice` in a request without tools with a 400: "'tool_choice' is only
/// allowed when 'tools' are specified".
#[test]
fn a_tool_choice_of_none_is_sent_only_with_tools() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params = ModelParams::new().tool_choice(ToolChoice::None);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["tool_choice"], "none");
    req.tools.clear();
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert!(v.get("tool_choice").is_none() && v.get("tools").is_none(), "{v}");
}

#[test]
fn tool_choice_named_serializes_as_object() {
    let p = provider();
    let req = ModelRequest {
        messages: vec![],
        tools: vec![],
        params: ModelParams {
            tool_choice: ToolChoice::Named("search".into()),
            ..ModelParams::default()
        },
    };
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["tool_choice"]["type"], "function");
    assert_eq!(v["tool_choice"]["function"]["name"], "search");
}

#[tokio::test]
async fn assembler_emits_text_deltas_and_done() {
    use harness_core::StopReason;

    let chunks = vec![
        sse(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-test","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-test","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-test","choices":[{"index":0,"delta":{"content":", world"},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-test","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        ),
        sse(r#"[DONE]"#),
    ];

    let mut s = std::pin::pin!(assemble(chunks));
    let mut text = String::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Text(t)) => text.push_str(&t),
            ProviderEvent::Done { content, stop, usage } => done = Some((content, stop, usage)),
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(text, "Hello, world");
    let (content, stop, usage) = done.expect("Done event");
    assert_eq!(content.len(), 1);
    assert_eq!(stop, StopReason::EndTurn);
    // No usage chunk in this fixture
    assert_eq!(usage.input_tokens, 0);
    assert_eq!(usage.output_tokens, 0);
}

#[tokio::test]
async fn assembler_accepts_null_fields() {
    let chunks = vec![
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"content":"Hi","role":"assistant","tool_calls":null,"reasoning_content":null},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":null,"model":null,"choices":[{"index":null,"delta":{"tool_calls":[{"index":null,"id":"call_1","type":"function","function":{"name":"echo","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":null,"usage":{"prompt_tokens":5,"completion_tokens":null,"total_tokens":null,"prompt_tokens_details":{"cached_tokens":null}}}"#,
        ),
        sse(r#"[DONE]"#),
    ];
    let events: Vec<ProviderEvent> = assemble(chunks).collect().await;
    assert!(matches!(&events[0], ProviderEvent::Delta(Delta::Text(t)) if t == "Hi"));
    let Some(ProviderEvent::Done { content, usage, .. }) = events.last() else {
        panic!("expected Done last: {events:?}");
    };
    let tool_use = content[1].as_tool_use().expect("tool_use block");
    assert_eq!(tool_use.name, "echo");
    assert_eq!((usage.input_tokens, usage.output_tokens), (5, 0));
}

/// Servers name it one way or the other, or send both while they move to the other.
#[tokio::test]
async fn reasoning_is_read_once_under_either_name() {
    for delta in [
        json!({"reasoning": "hm"}),
        json!({"reasoning_content": "hm"}),
        json!({"reasoning_content": "hm", "reasoning": "hm"}),
        json!({"reasoning_content": "", "reasoning": "hm"}),
        json!({"reasoning_content": null, "reasoning": "hm"}),
    ] {
        let chunk = |delta, finish| {
            let choice = json!({"index": 0, "delta": delta, "finish_reason": finish});
            sse(&json!({"id": "x", "choices": [choice]}).to_string())
        };
        let done = chunk(json!({"content": "a"}), json!("stop"));
        let events = assemble(vec![chunk(delta.clone(), json!(null)), done, sse("[DONE]")]);
        let Some(ProviderEvent::Done { content, .. }) = events.collect::<Vec<_>>().await.pop()
        else {
            panic!("no reply for {delta}");
        };
        let thinking = Block::Thinking(Thinking {
            text: "hm".into(),
            api: Some("openai".into()),
            ..Default::default()
        });
        assert_eq!(content, [thinking, Block::text("a")], "{delta}");
    }
}

#[tokio::test]
async fn assembler_streams_reasoning_and_puts_thinking_first() {
    use harness_core::StopReason;

    let chunks = vec![
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Let me "},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"reasoning_content":"think."},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"content":"Answer"},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":"{}"}}]},"finish_reason":null}]}"#,
        ),
        sse(r#"{"id":"x","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        sse("[DONE]"),
    ];
    let mut s = std::pin::pin!(assemble(chunks));
    let mut thinking_deltas = Vec::new();
    let mut text_deltas = Vec::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Thinking(t)) => thinking_deltas.push(t),
            ProviderEvent::Delta(Delta::Text(t)) => text_deltas.push(t),
            ProviderEvent::Delta(Delta::ToolInput { .. }) | ProviderEvent::Usage(_) => {}
            ProviderEvent::Done { content, stop, .. } => done = Some((content, stop)),
            ProviderEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(thinking_deltas, ["Let me ", "think."]);
    assert_eq!(text_deltas, ["Answer"]);
    let (content, stop) = done.expect("Done event");
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content.len(), 3);
    let thinking = content[0].as_thinking().expect("thinking first");
    assert_eq!(thinking.text, "Let me think.");
    assert_eq!(thinking.signature, None);
    assert_eq!(content[1].as_text().expect("text").text, "Answer");
    assert_eq!(content[2].as_tool_use().expect("tool use").id, "call_1");
}

#[tokio::test]
async fn assembler_stitches_partial_tool_call_args() {
    use harness_core::StopReason;

    let chunks = vec![
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":null,"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":""}}]},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"loc"}}]},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ation\": \"NYC\"}"}}]},"finish_reason":null}]}"#,
        ),
        sse(r#"{"id":"x","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        sse(r#"[DONE]"#),
    ];

    let received: Vec<_> = assemble(chunks).collect().await;
    assert_eq!(
        tool_input_deltas(&received),
        [
            ("call_1".into(), "get_weather".into(), r#"{"loc"#.into()),
            ("call_1".into(), "get_weather".into(), r#"ation": "NYC"}"#.into()),
        ]
    );
    let Some(ProviderEvent::Done { content, stop, .. }) = received.into_iter().last() else {
        panic!("expected Done last");
    };
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content.len(), 1);
    let tu = content[0].as_tool_use().expect("tool_use block");
    assert_eq!(tu.id, "call_1");
    assert_eq!(tu.name, "get_weather");
    assert_eq!(tu.input, json!({"location": "NYC"}));
}

#[tokio::test]
async fn assembler_preserves_usage_when_provider_sends_it() {
    let chunks = vec![
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[],"usage":{"prompt_tokens":42,"completion_tokens":7,"total_tokens":49,"prompt_tokens_details":{"cached_tokens":30}}}"#,
        ),
        sse(r#"[DONE]"#),
    ];
    let mut s = std::pin::pin!(assemble(chunks));
    let mut usage = None;
    while let Some(ev) = s.next().await {
        if let ProviderEvent::Done { usage: u, .. } = ev {
            usage = Some(u);
        }
    }
    let u = usage.expect("Done event");
    assert_eq!(u.input_tokens, 12);
    assert_eq!(u.output_tokens, 7);
    assert_eq!(u.cache_read_input_tokens, 30);
    assert_eq!(u.cache_creation_input_tokens, 0);
}

#[tokio::test]
async fn assembler_handles_multiple_tool_calls_in_one_completion() {
    use harness_core::StopReason;

    let chunks = vec![
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"role":"assistant","content":null,"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"f1","arguments":"{}"}}]},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"f2","arguments":"{\"k\":1}"}}]},"finish_reason":null}]}"#,
        ),
        sse(r#"{"id":"x","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        sse(r#"[DONE]"#),
    ];
    let received: Vec<_> = assemble(chunks).collect().await;
    assert_eq!(
        tool_input_deltas(&received),
        [
            ("call_a".into(), "f1".into(), "{}".into()),
            ("call_b".into(), "f2".into(), r#"{"k":1}"#.into()),
        ]
    );
    let Some(ProviderEvent::Done { content, stop, .. }) = received.into_iter().last() else {
        panic!("expected Done last");
    };
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content.len(), 2);
    let a = content[0].as_tool_use().unwrap();
    let b = content[1].as_tool_use().unwrap();
    assert_eq!(a.id, "call_a");
    assert_eq!(a.name, "f1");
    assert_eq!(b.id, "call_b");
    assert_eq!(b.name, "f2");
    assert_eq!(b.input, json!({"k": 1}));
}

#[tokio::test]
async fn assembler_yields_error_on_malformed_chunk() {
    let chunks = vec![sse("not json")];
    let mut s = std::pin::pin!(assemble(chunks));
    let mut got = None;
    while let Some(ev) = s.next().await {
        if let ProviderEvent::Error(e) = ev {
            got = Some(e);
            break;
        }
    }
    assert_eq!(got.expect("expected Error for malformed chunk").kind, ProviderErrorKind::Stream);
}

/// An application's block, which no provider knows.
fn custom() -> Block {
    Block::Custom(harness_core::Custom::new("test.custom", json!({})).unwrap())
}

fn message(role: Role, content: harness_core::Content) -> Arc<Message> {
    Arc::new(Message::new(role, content))
}

fn assert_unsupported(messages: Vec<Arc<Message>>, needle: &str) {
    let err = provider().build_wire(&request(messages)).expect_err("request must be rejected");
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
    assert!(!err.is_retryable());
    assert!(err.message.contains(needle), "message `{}` must mention `{needle}`", err.message);
}

#[test]
fn every_role_maps_to_its_wire_role() {
    let req = request(vec![
        Arc::new(Message::system("sys")),
        Arc::new(Message::user("hi")),
        Arc::new(Message::assistant("hello")),
        Arc::new(Message::tool_results(vec![ToolResult {
            id: "c1".into(),
            content: vec![Block::text("ok")],
            is_error: false,
            error_kind: None,
        }])),
    ]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    let roles: Vec<&str> =
        v["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
}

#[test]
fn tool_description_is_sent() {
    let v = serde_json::to_value(provider().build_wire(&request(vec![])).unwrap()).unwrap();
    assert_eq!(v["tools"][0]["function"]["description"], "Echo the input.");
    assert_eq!(v["tools"][0]["function"]["parameters"], json!({"type": "object"}));
}

#[test]
fn request_asks_for_stream_usage() {
    let v = serde_json::to_value(provider().build_wire(&request(vec![])).unwrap()).unwrap();
    assert_eq!(v["stream_options"]["include_usage"], true);
}

#[test]
fn request_without_stream_usage_sends_no_stream_options() {
    let provider =
        OpenAI::builder().api_key("test").model("gpt-test").include_usage(false).build().unwrap();
    let v = serde_json::to_value(provider.build_wire(&request(vec![])).unwrap()).unwrap();
    assert!(v.get("stream_options").is_none(), "{v}");
}

#[test]
fn signed_and_redacted_thinking_are_unsupported() {
    let thinking =
        Thinking { text: "hmm".into(), signature: Some("sig".into()), ..Default::default() };
    assert_unsupported(
        vec![message(Role::Assistant, vec![Block::Thinking(thinking)])],
        "signed `thinking`",
    );
    let redacted = RedactedThinking { data: "x".into(), api: None };
    assert_unsupported(
        vec![message(Role::Assistant, vec![Block::RedactedThinking(redacted)])],
        "`redacted_thinking`",
    );
}

#[test]
fn unknown_block_is_unsupported() {
    assert_unsupported(vec![message(Role::User, vec![custom()])], "`test.custom`");
}

#[test]
fn non_media_tool_result_block_is_unsupported() {
    let nested = ToolUse { id: "x".into(), name: "y".into(), input: json!({}) };
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![Block::ToolUse(nested)],
        is_error: false,
        error_kind: None,
    };
    assert_unsupported(
        vec![message(Role::Tool, vec![Block::ToolResult(tr)])],
        "`tool_use` block in a tool result message",
    );
}

#[test]
fn non_tool_result_block_in_tool_message_is_unsupported() {
    assert_unsupported(
        vec![message(Role::Tool, vec![Block::text("loose")])],
        "`text` block in a tool message",
    );
}

#[test]
fn tool_use_outside_assistant_is_unsupported() {
    let tu = ToolUse { id: "x".into(), name: "y".into(), input: json!({}) };
    assert_unsupported(
        vec![message(Role::User, vec![Block::ToolUse(tu)])],
        "`tool_use` block in a user",
    );
}

#[test]
fn non_text_system_block_is_unsupported() {
    let img = Image::new(Source::Inline { media_type: "image/png".into(), data: "AAAA".into() });
    assert_unsupported(
        vec![message(Role::System, vec![Block::Image(img)])],
        "`image` block in a system",
    );
}

#[tokio::test]
async fn unsupported_request_errors_without_sending() {
    use harness_core::Provider;

    // Nothing listens on port 1: a request that reached the network would fail with `Transport`.
    let p = provider_at("http://127.0.0.1:1");
    let mut s = p.complete(request(vec![message(Role::User, vec![custom()])]));
    match s.next().await {
        Some(ProviderEvent::Error(e)) => assert_eq!(e.kind, ProviderErrorKind::Unsupported),
        other => panic!("expected Unsupported error, got {other:?}"),
    }
    assert!(s.next().await.is_none());
}

#[tokio::test]
async fn http_error_includes_status_and_response_body() {
    use harness_core::Provider;

    let (url, server) = harness_testing::serve_once(
        "429 Too Many Requests",
        r#"{"error":{"message":"slow down"}}"#,
    )
    .await;
    let p = provider_at(&url);
    let mut s = p.complete(request(vec![Arc::new(Message::user("hi"))]));
    let err = match s.next().await {
        Some(ProviderEvent::Error(e)) => e,
        other => panic!("expected an error, got {other:?}"),
    };
    server.await.unwrap();
    assert_eq!(err.kind, ProviderErrorKind::RateLimited);
    assert_eq!(err.status, Some(429));
    assert!(err.is_retryable());
    assert!(err.detail().unwrap().contains("slow down"), "{err}");
    assert!(!err.detail().unwrap().contains("\"messages\""), "the request is in {err}");
}

async fn assemble_result(
    chunks: Vec<String>,
) -> Result<harness_core::StopReason, harness_core::ProviderError> {
    assemble_result_from(assemble(chunks)).await
}

#[tokio::test]
async fn assembler_maps_every_finish_reason() {
    use harness_core::StopReason;

    for (wire, expected) in [
        ("stop", StopReason::EndTurn),
        ("tool_calls", StopReason::ToolUse),
        ("length", StopReason::MaxTokens),
        ("content_filter", StopReason::Refusal),
        ("function_call", StopReason::Other("function_call".into())),
    ] {
        let chunk = format!(
            r#"{{"id":"x","choices":[{{"index":0,"delta":{{}},"finish_reason":"{wire}"}}]}}"#
        );
        let stop = assemble_result(vec![sse(&chunk), sse("[DONE]")]).await.unwrap();
        assert_eq!(stop, expected, "{wire}");
    }
}

#[tokio::test]
async fn assembler_errors_without_finish_reason() {
    let chunks = vec![
        sse(r#"{"id":"x","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#),
        sse("[DONE]"),
    ];
    let err = assemble_result(chunks).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Stream);
    assert!(err.message.contains("finish_reason"), "{err}");
}

#[tokio::test]
async fn assembler_classifies_in_stream_errors() {
    for (error, expected) in [
        (r#"{"message":"server exploded","type":"server_error"}"#, ProviderErrorKind::Server),
        (r#"{"message":"m","type":"api_error"}"#, ProviderErrorKind::Server),
        (r#"{"message":"m","code":500}"#, ProviderErrorKind::Server),
        (
            r#"{"message":"m","type":"tokens","code":"rate_limit_exceeded"}"#,
            ProviderErrorKind::RateLimited,
        ),
        (r#"{"message":"m","type":"rate_limit_error"}"#, ProviderErrorKind::RateLimited),
        (r#"{"message":"m","code":429}"#, ProviderErrorKind::RateLimited),
        (r#"{"message":"m","code":"429"}"#, ProviderErrorKind::RateLimited),
        (r#"{"message":"m","type":"overloaded_error"}"#, ProviderErrorKind::Overloaded),
        (r#"{"message":"m","code":"server_is_overloaded"}"#, ProviderErrorKind::Overloaded),
        (r#"{"message":"m","code":529}"#, ProviderErrorKind::Overloaded),
        (r#"{"message":"m","code":503}"#, ProviderErrorKind::Overloaded),
        (r#"{"message":"m","type":"invalid_request_error"}"#, ProviderErrorKind::InvalidRequest),
        (r#"{"message":"m","code":"invalid_api_key"}"#, ProviderErrorKind::Auth),
        (r#"{"message":"m","code":"insufficient_quota"}"#, ProviderErrorKind::Other),
        (r#""bare string""#, ProviderErrorKind::Stream),
    ] {
        let chunk = format!(r#"{{"error":{error}}}"#);
        let err = assemble_result(vec![sse(&chunk)]).await.unwrap_err();
        assert_eq!(err.kind, expected, "{error}");
        assert_eq!(err.detail(), Some(error));
        assert_eq!(err.message, "in-stream error");
    }
}

#[tokio::test]
async fn in_stream_error_code_takes_precedence_over_type() {
    let chunk = r#"{"error":{"message":"m","type":"server_error","code":"rate_limit_exceeded"}}"#;
    let err = assemble_result(vec![sse(chunk)]).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::RateLimited);
}

#[test]
fn error_tool_result_is_prefixed_once() {
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![Block::text("boom"), Block::text("!")],
        is_error: true,
        error_kind: None,
    };
    let req = request(vec![message(Role::Tool, vec![Block::ToolResult(tr)])]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["content"], "Error: boom\n!");
}

#[test]
fn error_tool_result_with_image_gets_a_leading_error_part() {
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![
            Block::text("see"),
            Block::Image(Image::new(Source::Inline {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            })),
        ],
        is_error: true,
        error_kind: None,
    };
    let req = request(vec![message(Role::Tool, vec![Block::ToolResult(tr)])]);
    let v =
        serde_json::to_value(provider_with_tool_result_images().build_wire(&req).unwrap()).unwrap();
    let parts = v["messages"][0]["content"].as_array().expect("parts");
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], json!({"type": "text", "text": "Error: "}));
    assert_eq!(parts[1]["text"], "see");
    assert_eq!(parts[2]["type"], "image_url");
}

#[tokio::test]
async fn assembler_keeps_refusal_text_and_stops_with_refusal() {
    use harness_core::StopReason;

    let chunks = vec![
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"refusal":"I can't "},"finish_reason":null}]}"#,
        ),
        sse(
            r#"{"id":"x","choices":[{"index":0,"delta":{"refusal":"help."},"finish_reason":null}]}"#,
        ),
        sse(r#"{"id":"x","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
        sse("[DONE]"),
    ];
    let mut s = std::pin::pin!(assemble(chunks));
    let mut deltas = String::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Text(t)) => deltas.push_str(&t),
            ProviderEvent::Delta(Delta::ToolInput { .. }) | ProviderEvent::Usage(_) => {}
            ProviderEvent::Delta(Delta::Thinking(t)) => panic!("unexpected thinking: {t}"),
            ProviderEvent::Done { content, stop, .. } => done = Some((content, stop)),
            ProviderEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    let (content, stop) = done.expect("Done event");
    assert_eq!(deltas, "I can't help.");
    assert_eq!(stop, StopReason::Refusal);
    assert_eq!(content.len(), 1);
    assert_eq!(content[0].as_text().expect("text").text, "I can't help.");
}

async fn assemble_result_from(
    events: impl futures::Stream<Item = ProviderEvent>,
) -> Result<harness_core::StopReason, harness_core::ProviderError> {
    let mut s = std::pin::pin!(events);
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Done { stop, .. } => return Ok(stop),
            ProviderEvent::Error(e) => return Err(e),
            ProviderEvent::Delta(_) | ProviderEvent::Usage(_) => {}
        }
    }
    panic!("stream ended without Done or Error");
}

fn tool_call_chunks(id: Option<&str>, arguments: &str) -> Vec<String> {
    let call = match id {
        Some(id) => json!({"index": 0, "id": id, "type": "function",
                           "function": {"name": "echo", "arguments": arguments}}),
        None => json!({"index": 0, "type": "function",
                       "function": {"name": "echo", "arguments": arguments}}),
    };
    let chunk = json!({"id": "x", "choices": [{"index": 0,
        "delta": {"tool_calls": [call]}, "finish_reason": "tool_calls"}]});
    vec![sse(&chunk.to_string()), sse("[DONE]")]
}

async fn assembled_tool_input(
    chunks: Vec<String>,
) -> Result<serde_json::Value, harness_core::ProviderError> {
    let mut s = std::pin::pin!(assemble(chunks));
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Done { content, .. } => {
                let tu = content[0].as_tool_use().expect("tool_use block");
                return Ok(tu.input.clone());
            }
            ProviderEvent::Error(e) => return Err(e),
            ProviderEvent::Delta(_) | ProviderEvent::Usage(_) => {}
        }
    }
    panic!("stream ended without Done or Error");
}

#[tokio::test]
async fn finished_arguments_that_are_not_an_object_are_kept_as_their_text() {
    for raw in [r#"{"text": "unterminated"#, "[1, 2]", "\"just a string\""] {
        let input = assembled_tool_input(tool_call_chunks(Some("c1"), raw)).await.unwrap();
        assert_eq!(input, json!(raw));

        let tu = ToolUse { id: "c1".into(), name: "echo".into(), input };
        let req = request(vec![message(Role::Assistant, vec![Block::ToolUse(tu)])]);
        let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
        let sent = v["messages"][0]["tool_calls"][0]["function"]["arguments"].as_str().unwrap();
        let sent: serde_json::Value = serde_json::from_str(sent).unwrap();
        assert_eq!(sent, json!({"raw_arguments": raw}));
    }
}

#[tokio::test]
async fn the_default_client_follows_no_redirect() {
    use harness_core::Provider;

    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let to = format!("http://{}", other.local_addr().unwrap());
    let (url, server) =
        harness_testing::serve_once(&format!("307 Moved\r\nlocation: {to}/v2"), "").await;
    let req = request(vec![Arc::new(Message::user("hi"))]);
    let events: Vec<_> = tokio::select! {
        events = provider_at(&url).complete(req).collect() => events,
        _ = other.accept() => panic!("the other host was sent the request"),
    };
    server.await.unwrap();
    let [ProviderEvent::Error(err)] = events.as_slice() else { panic!("{events:?}") };
    assert!(!err.is_retryable() && err.message.contains(&to), "{err}");
}

/// A stream of the deltas in `deltas`, then `finish_reason`.
fn delta_chunks(deltas: &[serde_json::Value], finish_reason: &str) -> Vec<String> {
    let chunk = |delta: &serde_json::Value, finish: Option<&str>| {
        json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}).to_string()
    };
    let mut chunks: Vec<String> = deltas.iter().map(|delta| chunk(delta, None)).collect();
    chunks.push(chunk(&json!({}), Some(finish_reason)));
    chunks.push("[DONE]".into());
    chunks
}

/// The tool uses, as (id, name, input), of the reply that `pieces` of tool calls make.
fn calls_of(
    pieces: &[serde_json::Value],
    finish_reason: &str,
) -> Result<Vec<(String, String, serde_json::Value)>, harness_core::ProviderError> {
    let deltas: Vec<_> = pieces.iter().map(|piece| json!({"tool_calls": [piece]})).collect();
    match assemble(delta_chunks(&deltas, finish_reason))
        .collect::<Vec<_>>()
        .now_or_never()
        .unwrap()
        .pop()
    {
        Some(ProviderEvent::Done { content, .. }) => Ok(Message::new(Role::Assistant, content)
            .tool_uses()
            .into_iter()
            .map(|t| (t.id.clone(), t.name.clone(), t.input.clone()))
            .collect()),
        Some(ProviderEvent::Error(e)) => Err(e),
        other => panic!("expected Done or Error last, got {other:?}"),
    }
}

#[test]
fn calls_whose_index_is_missing_or_shared_are_kept_apart_by_their_id() {
    for index in [json!({}), json!({"index": null}), json!({"index": 0})] {
        let piece = |fields: serde_json::Value| {
            let mut piece = index.clone();
            piece.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            piece
        };
        let calls = calls_of(
            &[
                piece(json!({"id": "a", "function": {"name": "read", "arguments": "{\"p\""}})),
                piece(json!({"function": {"arguments": ":1}"}})),
                piece(json!({"id": "b", "function": {"name": "write", "arguments": ""}})),
                piece(json!({"id": "b", "function": {"arguments": "{\"p\""}})),
                piece(json!({"function": {"arguments": ":2}"}})),
            ],
            "tool_calls",
        )
        .unwrap();
        assert_eq!(
            calls,
            [
                ("a".into(), "read".into(), json!({"p": 1})),
                ("b".into(), "write".into(), json!({"p": 2})),
            ],
            "{index}"
        );
    }
}

#[test]
fn interleaved_calls_without_an_index_are_assembled_by_id() {
    let calls = calls_of(
        &[
            json!({"id": "a", "function": {"name": "f", "arguments": "{"}}),
            json!({"id": "b", "function": {"name": "g", "arguments": "{\"x\""}}),
            json!({"id": "a", "function": {"arguments": "}"}}),
            json!({"id": "b", "function": {"arguments": ":1}"}}),
        ],
        "tool_calls",
    )
    .unwrap();
    assert_eq!(
        calls,
        [("a".into(), "f".into(), json!({})), ("b".into(), "g".into(), json!({"x": 1}))]
    );
}

#[test]
fn interleaved_calls_are_assembled_by_index() {
    let calls = calls_of(
        &[
            json!({"index": 7, "id": "a", "function": {"name": "f", "arguments": "{"}}),
            json!({"index": u64::MAX, "id": "b", "function": {"name": "g", "arguments": "{\"x\""}}),
            json!({"index": 7, "function": {"arguments": "}"}}),
            json!({"index": u64::MAX, "function": {"arguments": ":1}"}}),
        ],
        "stop",
    )
    .unwrap();
    assert_eq!(
        calls,
        [("a".into(), "f".into(), json!({})), ("b".into(), "g".into(), json!({"x": 1}))]
    );
}

#[test]
fn calls_that_cannot_be_told_apart_or_answered_are_errors() {
    let call = |index: u64, id: &str, name: &str| json!({"index": index, "id": id, "function": {"name": name, "arguments": "{}"}});
    for (pieces, needle) in [
        (vec![call(0, "a", "f"), call(1, "a", "f")], "two tool calls have the id `a`"),
        (vec![call(0, "a", "")], "`a` has no name"),
        (vec![json!({"function": {"name": "f"}})], "neither an index nor an id"),
        (vec![json!({"index": 0, "id": "a", "type": "custom"})], "type `custom`"),
    ] {
        let err = calls_of(&pieces, "tool_calls").unwrap_err();
        assert!(err.message.contains(needle), "{err} must mention {needle}");
        assert!(!err.is_retryable());
    }
}

#[test]
fn a_reply_cut_short_keeps_no_tool_uses() {
    for arguments in ["", "{\"path\":\"a", "{\"path\":\"a\"}"] {
        let piece =
            json!({"index": 0, "id": "a", "function": {"name": "write", "arguments": arguments}});
        for finish_reason in ["length", "content_filter", "some_future_reason"] {
            assert_eq!(calls_of(std::slice::from_ref(&piece), finish_reason).unwrap(), []);
        }
    }
}

#[test]
fn missing_arguments_are_empty_only_when_the_model_finished_calling() {
    let piece = json!({"index": 0, "id": "a", "function": {"name": "now"}});
    let calls = calls_of(std::slice::from_ref(&piece), "tool_calls").unwrap();
    assert_eq!(calls, [("a".into(), "now".into(), json!({}))]);
    // `stop` is also what a reply cut off by a stop sequence reports.
    let calls = calls_of(&[piece], "stop").unwrap();
    assert_eq!(calls, [("a".into(), "now".into(), json!(""))]);
}

#[tokio::test]
async fn output_there_is_no_block_for_is_an_error() {
    for (delta, needle) in [
        (json!({"function_call": {"name": "f", "arguments": "{}"}}), "`function_call`"),
        (json!({"audio": {"id": "a"}}), "`audio`"),
        (json!({"annotations": [{"type": "url_citation"}]}), "`annotations`"),
        (json!({"role": "user", "content": "x"}), "role `user`"),
    ] {
        let err = assemble_result(delta_chunks(&[delta], "stop")).await.unwrap_err();
        assert!(err.message.contains(needle), "{err} must mention {needle}");
    }
    let harmless = json!({"role": "", "content": "x", "annotations": [], "audio": null});
    assemble_result(delta_chunks(&[harmless], "stop")).await.unwrap();
}

#[tokio::test]
async fn a_second_choice_is_unsupported() {
    let chunk = json!({"choices": [
        {"index": 0, "delta": {"content": "The "}},
        {"index": 1, "delta": {"content": "No, "}},
    ]});
    let err = assemble_result(vec![chunk.to_string()]).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
}

#[tokio::test]
async fn a_response_that_ends_before_done_is_a_retryable_error() {
    let mut chunks = delta_chunks(&[json!({"content": "hi"})], "stop");
    chunks.pop();
    let err = assemble_result(chunks).await.unwrap_err();
    assert_eq!((err.kind, err.is_retryable()), (ProviderErrorKind::Transport, true));
}

#[test]
fn an_exhausted_balance_and_an_overloaded_model_are_told_from_their_status() {
    for (status, error, kind) in [
        (429, json!({"code": "slow_down", "type": "rate_limit_error"}), "RateLimited"),
        (429, json!({"code": "credit_balance_exhausted"}), "Other"),
        (429, json!({"code": null, "type": "insufficient_quota"}), "Other"),
        (503, json!({"code": "server_is_overloaded"}), "Overloaded"),
        (503, json!({}), "Server"),
        (400, json!({"code": "context_length_exceeded"}), "ContextOverflow"),
        (413, json!({"type": "invalid_request_error"}), "ContextOverflow"),
    ] {
        let body = json!({"error": error}).to_string();
        let err = crate::classify(harness_core::ProviderError::http(status, &body), &body);
        assert_eq!(format!("{:?}", err.kind), kind, "{status} {body}");
        let code = error["code"].as_str().or(error["type"].as_str());
        assert_eq!(err.code(), code, "{body}");
    }
    let err = crate::classify(harness_core::ProviderError::http(502, "<html>"), "<html>");
    assert_eq!(err.kind, ProviderErrorKind::Server);
}

#[test]
fn a_message_with_no_blocks_is_omitted() {
    for role in [Role::System, Role::User, Role::Assistant] {
        let req = request(vec![Arc::new(Message::user("q")), message(role, vec![])]);
        let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
        assert_eq!(v["messages"].as_array().unwrap().len(), 1, "{v}");
    }
}

/// `content` is "Required unless `tool_calls` or `function_call` is specified".
#[tokio::test]
async fn a_reply_cut_off_while_reasoning_is_not_sent_back_without_content() {
    let chunks = delta_chunks(
        &[json!({"role": "assistant", "reasoning_content": "Let me think"})],
        "length",
    );
    let events: Vec<_> = assemble(chunks).collect().await;
    let Some(ProviderEvent::Done { content, .. }) = events.into_iter().last() else {
        panic!("no reply")
    };
    let req = request(vec![
        Arc::new(Message::user("q")),
        message(Role::Assistant, content),
        Arc::new(Message::user("go on")),
    ]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    let sent = &v["messages"][1];
    assert_eq!(
        *sent,
        json!({"role": "assistant", "content": "", "reasoning_content": "Let me think"})
    );
}

/// "For tool messages, only type `text` is supported."
#[test]
fn an_image_in_a_tool_result_is_not_sent_in_a_tool_message() {
    let image =
        Image::new(Source::Inline { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() });
    for is_error in [false, true] {
        let content = vec![Block::text("see"), Block::Image(image.clone())];
        let result = ToolResult { id: "c1".into(), content, is_error, error_kind: None };
        let messages = || vec![message(Role::Tool, vec![Block::ToolResult(result.clone())])];
        assert_unsupported(messages(), "harness_middleware::LowerBlocks");
        assert_unsupported(messages(), "OpenAIBuilder::tool_result_images");
    }
}

#[test]
fn a_temperature_json_cannot_hold_is_unsupported() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params = ModelParams::new().temperature(f32::NAN);
    let err = provider().build_wire(&req).unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
}

#[tokio::test]
async fn assembler_reads_empty_arguments_as_an_empty_object() {
    let input = assembled_tool_input(tool_call_chunks(Some("c1"), "")).await.unwrap();
    assert_eq!(input, json!({}));
}

#[tokio::test]
async fn assembler_errors_on_a_tool_call_without_an_id() {
    for id in [None, Some("")] {
        let err = assembled_tool_input(tool_call_chunks(id, "{}")).await.unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::Stream, "{id:?}");
        assert!(err.message.contains("no id"), "{err}");
    }
}

#[test]
fn stop_and_extra_params_are_sent() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params.stop_sequences = vec!["END".into()];
    req.params.extra.insert("seed".into(), json!(7));
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["stop"], json!(["END"]));
    assert_eq!(v["seed"], 7);
}

#[test]
fn disable_thinking_is_sent_as_no_reasoning_effort() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params = ModelParams::new().disable_thinking().extra("seed", json!(7));
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["reasoning_effort"], "none");
    assert_eq!(v["seed"], 7);

    req.params = ModelParams::new().disable_thinking().extra("reasoning_effort", json!("low"));
    let err = provider().build_wire(&req).expect_err("request must be rejected");
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
    assert!(err.message.contains("`reasoning_effort`"), "{err}");
}

#[test]
fn extra_param_naming_a_provider_field_is_unsupported() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params.extra.insert("model".into(), json!("other"));
    let err = provider().build_wire(&req).expect_err("request must be rejected");
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
    assert!(err.message.contains("`model`"), "{err}");
}

#[test]
fn max_tokens_is_the_builders_and_sent_as_max_completion_tokens() {
    let req = request(vec![Arc::new(Message::user("hi"))]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert!(v.get("max_completion_tokens").is_none(), "{v}");

    let max = u64::from(u32::MAX) + 1;
    let provider =
        OpenAI::builder().api_key("test").model("gpt-test").max_tokens(max).build().unwrap();
    let v = serde_json::to_value(provider.build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["max_completion_tokens"], max);
    assert!(v.get("max_tokens").is_none(), "{v}");
}

#[test]
fn extra_max_completion_tokens_is_unsupported() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params.extra.insert("max_completion_tokens".into(), json!(5));
    let err = provider().build_wire(&req).expect_err("request must be rejected");
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
}

#[test]
fn fields_lists_every_serialized_field() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params = ModelParams {
        temperature: Some(0.5),
        tool_choice: ToolChoice::Required,
        stop_sequences: vec!["x".into()],
        ..ModelParams::default()
    };
    let provider =
        OpenAI::builder().api_key("test").model("gpt-test").max_tokens(10).build().unwrap();
    let v = serde_json::to_value(provider.build_wire(&req).unwrap()).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    let mut fields = wire::Request::FIELDS.to_vec();
    keys.sort();
    fields.sort();
    assert_eq!(keys, fields);
}

#[test]
fn build_requires_an_api_key_and_a_model() {
    use crate::BuildError;
    let err = OpenAI::builder().model("m").build().unwrap_err();
    assert!(matches!(err, BuildError::MissingCredential), "{err}");
    let err = OpenAI::builder().api_key("k").build().unwrap_err();
    assert!(matches!(err, BuildError::MissingModel), "{err}");
}

#[test]
fn debug_output_omits_the_api_key() {
    let p = OpenAI::builder().api_key("sk-secret").model("m").build().unwrap();
    assert!(!format!("{p:?}").contains("sk-secret"));
}

#[test]
fn from_env_reads_the_conventional_variables() {
    let vars: std::collections::HashMap<&str, &str> =
        [("OPENAI_API_KEY", "k"), ("OPENAI_BASE_URL", "http://x")].into();
    let p = crate::OpenAIBuilder::from_vars(|name| Ok(vars.get(name).map(|v| v.to_string())))
        .unwrap()
        .model("m")
        .build()
        .unwrap();
    assert_eq!((p.api_key.as_str(), p.base_url.as_str()), ("k", "http://x"));

    let err = crate::OpenAIBuilder::from_vars(|_| Ok(Some(String::new())))
        .unwrap()
        .model("m")
        .build()
        .unwrap_err();
    assert!(matches!(err, crate::BuildError::MissingCredential), "{err}");
}

#[test]
fn a_message_id_is_not_sent() {
    let body = |message| {
        let wire = provider().build_wire(&request(vec![Arc::new(message)])).unwrap();
        serde_json::to_value(wire).unwrap()
    };
    assert_eq!(body(Message::user("hi").with_id("m1")), body(Message::user("hi")));
}

#[test]
fn an_image_and_a_pdf_are_sent_from_where_the_api_can_read_them() {
    let pdf = Source::inline("application/pdf", b"pdf");
    let content = vec![
        Image::new(Source::url("https://example.com/a.png")).into(),
        Document::new(pdf.clone()).into(),
        Document::new(pdf).with_title("lease.pdf").into(),
        Document::new(Source::file(OpenAI::API, "file-1")).with_title("lease.pdf").into(),
    ];
    let wire = provider().build_wire(&request(vec![message(Role::User, content)])).unwrap();
    let data = "data:application/pdf;base64,cGRm";
    assert_eq!(
        serde_json::to_value(&wire).unwrap()["messages"][0]["content"],
        json!([
            {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}},
            {"type": "file", "file": {"filename": "document.pdf", "file_data": data}},
            {"type": "file", "file": {"filename": "lease.pdf", "file_data": data}},
            {"type": "file", "file": {"file_id": "file-1"}},
        ])
    );
}

#[test]
fn media_the_api_cannot_read_is_unsupported() {
    let url = || Source::url("https://example.com/a");
    let user = |block: Block| vec![message(Role::User, vec![block])];
    let file = Source::file("other", "file-1");
    for (block, needle) in [
        (Image::new(Source::file(OpenAI::API, "file-1")).into(), "`image` block in a file of"),
        (Image::new(Source::reference("r")).into(), "a reference that nothing resolved"),
        (Document::new(url()).into(), "`attached_document` block at a URL"),
        (Document::new(file).into(), "`attached_document` block in a file of `other`"),
        (Document::new(Source::inline("text/plain", b"t")).into(), "of type `text/plain`"),
        (Document::new(Source::reference("r")).into(), "a reference that nothing resolved"),
    ] {
        assert_unsupported(user(block), needle);
    }
    let pdf = || Block::from(Document::new(Source::inline("application/pdf", b"pdf")));
    assert_unsupported(vec![message(Role::Assistant, vec![pdf()])], "in a assistant message");
    let result =
        ToolResult { id: "c1".into(), content: vec![pdf()], is_error: false, error_kind: None };
    let req = request(vec![Arc::new(Message::tool_results(vec![result]))]);
    let error = provider_with_tool_result_images().build_wire(&req).unwrap_err();
    assert!(error.message.contains("`attached_document` block in a tool result"), "{error}");
}

#[test]
fn reasoning_of_another_api_is_left_out() {
    let thought = |api: Option<&str>| {
        let (text, api) = ("hm".into(), api.map(Into::into));
        Block::Thinking(Thinking { text, api, ..Default::default() })
    };
    let redacted = RedactedThinking { data: "x".into(), api: Some("other".into()) };
    let foreign = vec![thought(Some("other")), Block::RedactedThinking(redacted)];
    let mut spoke = foreign.clone();
    spoke.extend([thought(Some("openai")), Block::text("a")]);
    let req = request(vec![
        Arc::new(Message::user("q")),
        Arc::new(Message::new(Role::Assistant, foreign)),
        Arc::new(Message::user("r")),
        Arc::new(Message::new(Role::Assistant, spoke)),
        Arc::new(Message::user("s")),
    ]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    let sent = v["messages"].as_array().unwrap();
    let own = sent.iter().find(|message| message["role"] == "assistant").unwrap();
    assert_eq!(sent.iter().filter(|message| message["role"] == "assistant").count(), 1, "{v}");
    assert_eq!(own["reasoning_content"], "hm");
    assert_eq!(own["content"], json!([{"type": "text", "text": "a"}]));
}

#[test]
fn effort_is_sent_as_the_reasoning_effort() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    for (effort, sent) in [(Effort::Minimal, "minimal"), (Effort::XHigh, "xhigh")] {
        req.params = ModelParams::new().effort(effort);
        let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
        assert_eq!(v["reasoning_effort"], sent);
    }
    let low = ModelParams::new().effort(Effort::Low);
    for params in [low.clone().disable_thinking(), low.extra("reasoning_effort", json!("low"))] {
        req.params = params;
        let err = provider().build_wire(&req).expect_err("request must be rejected");
        assert_eq!(err.kind, ProviderErrorKind::Unsupported);
        assert!(err.message.contains("ModelParams::effort"), "{err}");
    }
}

#[tokio::test]
async fn an_image_the_api_could_not_read_is_unreadable_media() {
    let error = json!({"message": "m", "type": "invalid_request_error", "code": "invalid_image"});
    let body = json!({ "error": error }).to_string();
    let response = crate::classify(harness_core::ProviderError::http(400, &body), &body);
    let in_stream = assemble_result(vec![sse(&body)]).await.unwrap_err();
    for error in [response, in_stream] {
        assert_eq!(error.kind, ProviderErrorKind::UnreadableMedia);
    }
}
