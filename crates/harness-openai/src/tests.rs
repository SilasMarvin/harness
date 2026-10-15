//! Tests for the OpenAI provider.
//!
//! - Round-trip the wire types through serde (Request, Message, ContentPart, ...).
//! - Drive the streaming assembler with a canned sequence of SSE chunks.
//! - Round-trip the provider-agnostic `ModelRequest` → `wire::Request` via `build_wire`.

use std::sync::Arc;

use futures::stream::StreamExt;
use futures::stream::{self};
use harness_core::Delta;
use harness_core::Image;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::Text;
use harness_core::Thinking;
use harness_core::ToolChoice;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use serde_json::json;

use crate::OpenAI;
use crate::streaming::assemble;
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

fn sse(data: &str) -> eventsource_stream::Event {
    eventsource_stream::Event {
        event: String::new(),
        data: data.to_string(),
        id: String::new(),
        retry: None,
    }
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
    let received: Vec<_> = assemble(sse_stream(events)).collect().await;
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
    let received: Vec<_> = assemble(sse_stream(events)).collect().await;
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
    let received: Vec<_> = assemble(sse_stream(events)).collect().await;
    assert_eq!(tool_input_deltas(&received), [("t".into(), "echo".into(), r#"{"text":1}"#.into())]);
}

fn sse_stream(
    events: Vec<eventsource_stream::Event>,
) -> impl futures::Stream<Item = Result<eventsource_stream::Event, harness_core::ProviderError>> {
    stream::iter(events.into_iter().map(Ok))
}

// -----------------------------------------------------------------------------
// Wire types: round-trip
// -----------------------------------------------------------------------------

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

// -----------------------------------------------------------------------------
// build_wire — harness → OpenAI conversion
// -----------------------------------------------------------------------------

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
        content: vec![Box::new(Text { text: "echoed: ping".into() })],
        is_error: false,
    };
    let req = request(vec![Arc::new(Message { role: Role::Tool, content: vec![Box::new(tr)] })]);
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
fn multi_tool_result_message_emits_one_object_per_result() {
    let p = provider();
    let t1 = ToolResult {
        id: "a".into(),
        content: vec![Box::new(Text { text: "first".into() })],
        is_error: false,
    };
    let t2 = ToolResult {
        id: "b".into(),
        content: vec![Box::new(Text { text: "second".into() })],
        is_error: true,
    };
    let req = request(vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![Box::new(t1), Box::new(t2)],
    })]);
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
    let req =
        request(vec![Arc::new(Message { role: Role::Assistant, content: vec![Box::new(tu)] })]);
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
            Box::new(Thinking { text: "First, ".into(), signature: None }),
            Box::new(Thinking { text: "check the weather.".into(), signature: None }),
            Box::new(Text { text: "Checking.".into() }),
            Box::new(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({}) }),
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
fn assistant_without_thinking_omits_reasoning_content() {
    let req = request(vec![Arc::new(Message::assistant("hello"))]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert!(v["messages"][0].get("reasoning_content").is_none());
}

#[test]
fn user_image_emits_image_url_data_block() {
    let p = provider();
    let req = request(vec![Arc::new(Message {
        role: Role::User,
        content: vec![
            Box::new(Text { text: "what is in this image?".into() }),
            Box::new(Image { media_type: "image/png".into(), data: "AAAA".into() }),
        ],
    })]);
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
        content: vec![Box::new(Text { text: "echoed: ping".into() })],
        is_error: false,
    };
    let req = request(vec![Arc::new(Message { role: Role::Tool, content: vec![Box::new(tr)] })]);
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
        content: vec![Box::new(harness_core::Json { value: serde_json::json!({"sum": 5}) })],
        is_error: false,
    };
    let req = request(vec![Arc::new(Message { role: Role::Tool, content: vec![Box::new(tr)] })]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["content"], r#"{"sum":5}"#);
}

#[test]
fn multimodal_tool_result_emits_array_content() {
    let p = provider();
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![
            Box::new(Text { text: "see attached".into() }),
            Box::new(Image { media_type: "image/png".into(), data: "BBBB".into() }),
        ],
        is_error: false,
    };
    let req = request(vec![Arc::new(Message { role: Role::Tool, content: vec![Box::new(tr)] })]);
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

// -----------------------------------------------------------------------------
// Streaming assembler
// -----------------------------------------------------------------------------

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

    let mut s = std::pin::pin!(assemble(sse_stream(chunks)));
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
    let events: Vec<ProviderEvent> = assemble(sse_stream(chunks)).collect().await;
    assert!(matches!(&events[0], ProviderEvent::Delta(Delta::Text(t)) if t == "Hi"));
    let Some(ProviderEvent::Done { content, usage, .. }) = events.last() else {
        panic!("expected Done last: {events:?}");
    };
    let tool_use = content[1].as_any().downcast_ref::<ToolUse>().expect("tool_use block");
    assert_eq!(tool_use.name, "echo");
    assert_eq!((usage.input_tokens, usage.output_tokens), (5, 0));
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
    let mut s = std::pin::pin!(assemble(sse_stream(chunks)));
    let mut thinking_deltas = Vec::new();
    let mut text_deltas = Vec::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Thinking(t)) => thinking_deltas.push(t),
            ProviderEvent::Delta(Delta::Text(t)) => text_deltas.push(t),
            ProviderEvent::Delta(Delta::ToolInput { .. }) => {}
            ProviderEvent::Done { content, stop, .. } => done = Some((content, stop)),
            ProviderEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(thinking_deltas, ["Let me ", "think."]);
    assert_eq!(text_deltas, ["Answer"]);
    let (content, stop) = done.expect("Done event");
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content.len(), 3);
    let thinking = content[0].as_any().downcast_ref::<Thinking>().expect("thinking first");
    assert_eq!(thinking.text, "Let me think.");
    assert_eq!(thinking.signature, None);
    assert_eq!(content[1].as_any().downcast_ref::<Text>().expect("text").text, "Answer");
    assert_eq!(content[2].as_any().downcast_ref::<ToolUse>().expect("tool use").id, "call_1");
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

    let received: Vec<_> = assemble(sse_stream(chunks)).collect().await;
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
    let tu = content[0].as_any().downcast_ref::<ToolUse>().expect("tool_use block");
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
    let mut s = std::pin::pin!(assemble(sse_stream(chunks)));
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
    let received: Vec<_> = assemble(sse_stream(chunks)).collect().await;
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
    let a = content[0].as_any().downcast_ref::<ToolUse>().unwrap();
    let b = content[1].as_any().downcast_ref::<ToolUse>().unwrap();
    assert_eq!(a.id, "call_a");
    assert_eq!(a.name, "f1");
    assert_eq!(b.id, "call_b");
    assert_eq!(b.name, "f2");
    assert_eq!(b.input, json!({"k": 1}));
}

#[tokio::test]
async fn assembler_yields_error_on_malformed_chunk() {
    let chunks = vec![sse("not json")];
    let mut s = std::pin::pin!(assemble(sse_stream(chunks)));
    let mut got = None;
    while let Some(ev) = s.next().await {
        if let ProviderEvent::Error(e) = ev {
            got = Some(e);
            break;
        }
    }
    assert_eq!(got.expect("expected Error for malformed chunk").kind, ProviderErrorKind::Stream);
}

// -----------------------------------------------------------------------------
// Roles, tool descriptions, unsupported blocks, errors
// -----------------------------------------------------------------------------

/// A block type no provider knows.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Custom;

#[typetag::serde(name = "openai_test_custom")]
impl harness_core::Block for Custom {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn clone_box(&self) -> Box<dyn harness_core::Block> {
        Box::new(self.clone())
    }
}

fn message(role: Role, content: harness_core::Content) -> Arc<Message> {
    Arc::new(Message { role, content })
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
            content: vec![Box::new(Text { text: "ok".into() })],
            is_error: false,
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
    let thinking = Thinking { text: "hmm".into(), signature: Some("sig".into()) };
    assert_unsupported(
        vec![message(Role::Assistant, vec![Box::new(thinking)])],
        "signed `thinking`",
    );
    let redacted = RedactedThinking { data: "x".into() };
    assert_unsupported(
        vec![message(Role::Assistant, vec![Box::new(redacted)])],
        "`redacted_thinking`",
    );
}

#[test]
fn unknown_block_is_unsupported() {
    assert_unsupported(vec![message(Role::User, vec![Box::new(Custom)])], "`openai_test_custom`");
}

#[test]
fn non_media_tool_result_block_is_unsupported() {
    let nested = ToolUse { id: "x".into(), name: "y".into(), input: json!({}) };
    let tr = ToolResult { id: "c1".into(), content: vec![Box::new(nested)], is_error: false };
    assert_unsupported(
        vec![message(Role::Tool, vec![Box::new(tr)])],
        "`tool_use` block in a tool result message",
    );
}

#[test]
fn non_tool_result_block_in_tool_message_is_unsupported() {
    assert_unsupported(
        vec![message(Role::Tool, vec![Box::new(Text { text: "loose".into() })])],
        "`text` block in a tool message",
    );
}

#[test]
fn tool_use_outside_assistant_is_unsupported() {
    let tu = ToolUse { id: "x".into(), name: "y".into(), input: json!({}) };
    assert_unsupported(vec![message(Role::User, vec![Box::new(tu)])], "`tool_use` block in a user");
}

#[test]
fn non_text_system_block_is_unsupported() {
    let img = Image { media_type: "image/png".into(), data: "AAAA".into() };
    assert_unsupported(
        vec![message(Role::System, vec![Box::new(img)])],
        "`image` block in a system",
    );
}

#[tokio::test]
async fn unsupported_request_errors_without_sending() {
    use harness_core::Provider;

    // Nothing listens on port 1: a request that reached the network would fail with `Transport`.
    let p = provider_at("http://127.0.0.1:1");
    let mut s = p.complete(request(vec![message(Role::User, vec![Box::new(Custom)])]));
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
    assert!(err.message.contains("slow down"), "{err}");
    assert!(!err.message.contains("\"messages\""), "request body leaked into: {err}");
}

// -----------------------------------------------------------------------------
// Streaming assembler: stop reasons, loud failure
// -----------------------------------------------------------------------------

async fn assemble_result(
    chunks: Vec<eventsource_stream::Event>,
) -> Result<harness_core::StopReason, harness_core::ProviderError> {
    assemble_result_from(sse_stream(chunks)).await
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
        (r#"{"message":"m","code":"insufficient_quota"}"#, ProviderErrorKind::Stream),
        (r#""bare string""#, ProviderErrorKind::Stream),
    ] {
        let chunk = format!(r#"{{"error":{error}}}"#);
        let err = assemble_result(vec![sse(&chunk)]).await.unwrap_err();
        assert_eq!(err.kind, expected, "{error}");
        assert!(err.message.contains(error), "{err} must carry {error}");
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
        content: vec![Box::new(Text { text: "boom".into() }), Box::new(Text { text: "!".into() })],
        is_error: true,
    };
    let req = request(vec![message(Role::Tool, vec![Box::new(tr)])]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["content"], "Error: boom!");
}

#[test]
fn error_tool_result_with_image_gets_a_leading_error_part() {
    let tr = ToolResult {
        id: "c1".into(),
        content: vec![
            Box::new(Text { text: "see".into() }),
            Box::new(Image { media_type: "image/png".into(), data: "AAAA".into() }),
        ],
        is_error: true,
    };
    let req = request(vec![message(Role::Tool, vec![Box::new(tr)])]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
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
    let mut s = std::pin::pin!(assemble(sse_stream(chunks)));
    let mut deltas = String::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Text(t)) => deltas.push_str(&t),
            ProviderEvent::Delta(Delta::ToolInput { .. }) => {}
            ProviderEvent::Delta(Delta::Thinking(t)) => panic!("unexpected thinking: {t}"),
            ProviderEvent::Done { content, stop, .. } => done = Some((content, stop)),
            ProviderEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    let (content, stop) = done.expect("Done event");
    assert_eq!(deltas, "I can't help.");
    assert_eq!(stop, StopReason::Refusal);
    assert_eq!(content.len(), 1);
    assert_eq!(content[0].as_any().downcast_ref::<Text>().expect("text").text, "I can't help.");
}

#[test]
fn sse_transport_errors_are_retryable_transport_and_parse_errors_are_stream() {
    use eventsource_stream::EventStreamError;

    let err = crate::sse_error(EventStreamError::Transport("connection reset"));
    assert_eq!((err.kind, err.is_retryable()), (ProviderErrorKind::Transport, true));

    let utf8 = String::from_utf8(vec![0xff]).unwrap_err();
    let err = crate::sse_error(EventStreamError::<&str>::Utf8(utf8));
    assert_eq!((err.kind, err.is_retryable()), (ProviderErrorKind::Stream, false));
}

#[tokio::test]
async fn assembler_passes_classified_sse_errors_through() {
    let events = futures::stream::iter(vec![Err(harness_core::ProviderError::transport("reset"))]);
    let err = assemble_result_from(events).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Transport);
}

async fn assemble_result_from(
    events: impl futures::Stream<Item = Result<eventsource_stream::Event, harness_core::ProviderError>>,
) -> Result<harness_core::StopReason, harness_core::ProviderError> {
    let mut s = std::pin::pin!(assemble(events));
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Done { stop, .. } => return Ok(stop),
            ProviderEvent::Error(e) => return Err(e),
            ProviderEvent::Delta(_) => {}
        }
    }
    panic!("stream ended without Done or Error");
}

// -----------------------------------------------------------------------------
// Malformed tool calls
// -----------------------------------------------------------------------------

fn tool_call_chunks(id: Option<&str>, arguments: &str) -> Vec<eventsource_stream::Event> {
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
    chunks: Vec<eventsource_stream::Event>,
) -> Result<serde_json::Value, harness_core::ProviderError> {
    let mut s = std::pin::pin!(assemble(sse_stream(chunks)));
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Done { content, .. } => {
                let tu = content[0].as_any().downcast_ref::<ToolUse>().expect("tool_use block");
                return Ok(tu.input.clone());
            }
            ProviderEvent::Error(e) => return Err(e),
            ProviderEvent::Delta(_) => {}
        }
    }
    panic!("stream ended without Done or Error");
}

#[tokio::test]
async fn assembler_keeps_arguments_that_are_not_an_object_as_the_raw_string() {
    for raw in [r#"{"text": "unterminated"#, "[1, 2]", "\"just a string\""] {
        let input = assembled_tool_input(tool_call_chunks(Some("c1"), raw)).await.unwrap();
        assert_eq!(input, json!(raw), "{raw}");
    }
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
fn raw_tool_arguments_are_sent_back_verbatim() {
    let raw = r#"{"text": "unterminated"#;
    let tu = ToolUse { id: "c1".into(), name: "echo".into(), input: json!(raw) };
    let req =
        request(vec![Arc::new(Message { role: Role::Assistant, content: vec![Box::new(tu)] })]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["tool_calls"][0]["function"]["arguments"], raw);
}

// -----------------------------------------------------------------------------
// Model params, builder, and environment
// -----------------------------------------------------------------------------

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
