//! Tests for the Anthropic provider.
//!
//! Three layers:
//! - Round-trip the wire types through serde (Request, StreamEvent, ContentBlock).
//! - Drive the streaming assembler with a canned sequence of SSE events.
//! - Round-trip the provider-agnostic `Request` → `wire::Request` via `build_wire`.

use std::sync::Arc;

use futures::stream::StreamExt;
use futures::stream::{self};
use harness_core::Delta;
use harness_core::Image;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::Request;
use harness_core::Role;
use harness_core::Text;
use harness_core::Thinking;
use harness_core::ToolChoice;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use serde_json::json;

use crate::Anthropic;
use crate::streaming::assemble;
use crate::wire::ContentBlock;
use crate::wire::ContentDelta;
use crate::wire::ImageSource;
use crate::wire::StreamEvent;
use crate::wire::{self};

fn provider() -> Anthropic {
    Anthropic::builder().api_key("test").default_model("claude-test").build().unwrap()
}

fn provider_at(url: &str) -> Anthropic {
    Anthropic::builder().api_key("test").default_model("claude-test").base_url(url).build().unwrap()
}

fn request(messages: Vec<Arc<Message>>) -> Request {
    Request { messages, tools: Vec::new(), params: ModelParams::default() }
}

/// Build a Stream<Result<Event, _>> for feeding the assembler in tests.
fn sse_stream(
    events: Vec<eventsource_stream::Event>,
) -> impl futures::Stream<Item = Result<eventsource_stream::Event, harness_core::ProviderError>> {
    stream::iter(events.into_iter().map(Ok))
}

fn sse(data: &str) -> eventsource_stream::Event {
    eventsource_stream::Event {
        event: String::new(),
        data: data.to_string(),
        id: String::new(),
        retry: None,
    }
}

/// Async helper: drain an assemble() stream into (deltas, optional Done).
async fn drain(
    s: impl futures::Stream<Item = ProviderEvent>,
) -> (Vec<String>, Option<harness_core::Usage>) {
    let mut out = Vec::new();
    let mut usage = None;
    let mut s = std::pin::pin!(s);
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Text(t)) => out.push(t),
            ProviderEvent::Done { usage: u, .. } => usage = Some(u),
            _ => {}
        }
    }
    (out, usage)
}

// -----------------------------------------------------------------------------
// wire::Request shape
// -----------------------------------------------------------------------------

#[test]
fn request_round_trip_minimal() {
    let req = wire::Request {
        model: "claude-test".into(),
        max_tokens: 1024,
        system: None,
        messages: vec![wire::Message {
            role: wire::Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }],
        tools: vec![],
        temperature: None,
        stream: true,
        tool_choice: None,
        stop_sequences: vec![],
        extra: Default::default(),
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["model"], "claude-test");
    assert_eq!(v["max_tokens"], 1024);
    assert_eq!(v["messages"][0]["content"][0]["type"], "text");
    assert_eq!(v["messages"][0]["content"][0]["text"], "hi");
    assert!(v.get("system").is_none());
    assert!(v.get("tools").is_none());
    assert!(v.get("tool_choice").is_none());
    let back: wire::Request = serde_json::from_value(v).unwrap();
    assert_eq!(back.messages[0].content[0], ContentBlock::Text { text: "hi".into() });
}

#[test]
fn request_tool_choice_serializes_both_forms() {
    let req = wire::Request {
        model: "claude-test".into(),
        max_tokens: 1024,
        system: None,
        messages: vec![],
        tools: vec![],
        temperature: None,
        stream: true,
        tool_choice: Some(wire::ToolChoice::Any),
        stop_sequences: vec![],
        extra: Default::default(),
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["tool_choice"]["type"], "any");

    let req = wire::Request {
        tool_choice: Some(wire::ToolChoice::Tool { name: "search".into() }),
        ..req
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["tool_choice"]["type"], "tool");
    assert_eq!(v["tool_choice"]["name"], "search");
}

#[test]
fn content_block_image_round_trip() {
    let block = ContentBlock::Image {
        source: ImageSource::Base64 { media_type: "image/png".into(), data: "AAAA".into() },
    };
    let v = serde_json::to_value(&block).unwrap();
    assert_eq!(v["type"], "image");
    assert_eq!(v["source"]["type"], "base64");
    assert_eq!(v["source"]["media_type"], "image/png");
    assert_eq!(v["source"]["data"], "AAAA");
    let back: ContentBlock = serde_json::from_value(v).unwrap();
    assert_eq!(back, block);
}

#[test]
fn content_block_thinking_with_signature_round_trips() {
    let block = ContentBlock::Thinking {
        thinking: "let me think".into(),
        signature: Some("sig-xyz".into()),
    };
    let v = serde_json::to_value(&block).unwrap();
    assert_eq!(v["type"], "thinking");
    assert_eq!(v["thinking"], "let me think");
    assert_eq!(v["signature"], "sig-xyz");
    let back: ContentBlock = serde_json::from_value(v).unwrap();
    assert_eq!(back, block);

    let block = ContentBlock::Thinking { thinking: "no sig".into(), signature: None };
    let v = serde_json::to_value(&block).unwrap();
    assert!(v.get("signature").is_none());
}

#[test]
fn stream_event_round_trip_message_start() {
    let ev = StreamEvent::MessageStart {
        message: wire::MessageStart {
            id: "msg_1".into(),
            kind: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "claude-test".into(),
            stop_reason: None,
            stop_sequence: None,
            usage: wire::Usage {
                input_tokens: Some(12),
                output_tokens: Some(1),
                ..wire::Usage::default()
            },
        },
    };
    let v = serde_json::to_value(&ev).unwrap();
    assert_eq!(v["type"], "message_start");
    assert_eq!(v["message"]["usage"]["input_tokens"], 12);
    let back: StreamEvent = serde_json::from_value(v).unwrap();
    if let StreamEvent::MessageStart { message } = back {
        assert_eq!(message.usage.input_tokens, Some(12));
    } else {
        panic!("wrong variant");
    }
}

#[test]
fn stream_event_round_trip_content_delta() {
    let ev = StreamEvent::ContentBlockDelta {
        index: 2,
        delta: ContentDelta::InputJsonDelta { partial_json: "{\"loc".into() },
    };
    let v = serde_json::to_value(&ev).unwrap();
    assert_eq!(v["type"], "content_block_delta");
    assert_eq!(v["index"], 2);
    assert_eq!(v["delta"]["type"], "input_json_delta");
    assert_eq!(v["delta"]["partial_json"], "{\"loc");
    let back: StreamEvent = serde_json::from_value(v).unwrap();
    if let StreamEvent::ContentBlockDelta { index, delta } = back {
        assert_eq!(index, 2);
        assert!(matches!(
            delta,
            ContentDelta::InputJsonDelta { partial_json } if partial_json == "{\"loc"
        ));
    } else {
        panic!("wrong variant");
    }
}

// -----------------------------------------------------------------------------
// build_wire() — harness Request → wire Request conversion
// -----------------------------------------------------------------------------

#[test]
fn user_image_emits_base64_source_block() {
    let p = provider();
    let req = request(vec![Arc::new(Message {
        role: Role::User,
        content: vec![
            Box::new(Text { text: "what is this?".into() }),
            Box::new(Image { media_type: "image/png".into(), data: "AAAA".into() }),
        ],
    })]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let content = v["messages"][0]["content"].as_array().expect("content is array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "what is this?");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["type"], "base64");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
    assert_eq!(content[1]["source"]["data"], "AAAA");
}

#[test]
fn system_message_is_hoisted_to_top_level() {
    let p = provider();
    let req =
        request(vec![Arc::new(Message::system("you are concise.")), Arc::new(Message::user("hi"))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["system"], "you are concise.");
    let msgs = v["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["role"], "user");
}

#[test]
fn multiple_system_messages_join_with_blank_line() {
    let p = provider();
    let req = request(vec![
        Arc::new(Message::system("be brief.")),
        Arc::new(Message::system("use lowercase.")),
    ]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["system"], "be brief.\n\nuse lowercase.");
}

#[test]
fn tool_use_survives_round_trip() {
    let p = provider();
    let req = request(vec![Arc::new(Message {
        role: Role::Assistant,
        content: vec![Box::new(ToolUse {
            id: "c1".into(),
            name: "search".into(),
            input: json!({"q": "rust"}),
        })],
    })]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let block = &v["messages"][0]["content"][0];
    assert_eq!(block["type"], "tool_use");
    assert_eq!(block["id"], "c1");
    assert_eq!(block["name"], "search");
    assert_eq!(block["input"]["q"], "rust");
}

#[test]
fn tool_result_emits_tool_use_id_with_is_error() {
    let p = provider();
    let req = request(vec![Arc::new(Message {
        role: Role::Tool,
        content: vec![Box::new(ToolResult {
            id: "c1".into(),
            is_error: true,
            content: vec![Box::new(Text { text: "boom".into() })],
        })],
    })]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let block = &v["messages"][0]["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["tool_use_id"], "c1");
    assert_eq!(block["is_error"], true);
    assert_eq!(block["content"][0]["text"], "boom");
}

#[test]
fn thinking_block_with_signature_serializes_signature_top_level() {
    let p = provider();
    let req = request(vec![Arc::new(Message {
        role: Role::Assistant,
        content: vec![Box::new(Thinking {
            text: "considering options".into(),
            signature: Some("sig-abc".into()),
        })],
    })]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let block = &v["messages"][0]["content"][0];
    assert_eq!(block["type"], "thinking");
    assert_eq!(block["thinking"], "considering options");
    assert_eq!(block["signature"], "sig-abc");
}

#[test]
fn tool_choice_required_serializes_as_any() {
    let p = provider();
    let req = Request {
        messages: vec![],
        tools: vec![ToolSpec {
            output_schema: None,
            name: "search".into(),
            description: "Search the web.".into(),
            schema: json!({"type": "object"}),
        }],
        params: ModelParams { tool_choice: Some(ToolChoice::Required), ..ModelParams::default() },
    };
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["tool_choice"]["type"], "any");
    assert_eq!(v["tools"][0]["name"], "search");
    assert_eq!(v["tools"][0]["description"], "Search the web.");
    assert_eq!(v["tools"][0]["input_schema"], json!({"type": "object"}));
}

#[test]
fn tool_choice_named_serializes_as_object() {
    let p = provider();
    let req = Request {
        messages: vec![],
        tools: vec![],
        params: ModelParams {
            tool_choice: Some(ToolChoice::Named("search".into())),
            ..ModelParams::default()
        },
    };
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["tool_choice"]["type"], "tool");
    assert_eq!(v["tool_choice"]["name"], "search");
}

// -----------------------------------------------------------------------------
// Streaming assembler
// -----------------------------------------------------------------------------

#[tokio::test]
async fn assembler_emits_text_deltas_and_done() {
    use harness_core::StopReason;

    let events = vec![
        sse(
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-test","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#,
        ),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":", world"}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":0}"#),
        sse(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}"#,
        ),
        sse(r#"{"type":"message_stop"}"#),
    ];

    let mut s = std::pin::pin!(assemble(sse_stream(events)));
    let mut chunks = Vec::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Text(t)) => chunks.push(t),
            ProviderEvent::Done { content, stop, usage } => done = Some((content, stop, usage)),
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(chunks.join(""), "Hello, world");
    let (content, stop, usage) = done.expect("Done event");
    assert_eq!(content.len(), 1);
    assert_eq!(stop, StopReason::EndTurn);
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.output_tokens, 2);
}

#[tokio::test]
async fn assembler_stitches_partial_json_into_tool_use() {
    use harness_core::StopReason;

    let events = vec![
        sse(
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-test","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":1}}}"#,
        ),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"get_weather","input":{}}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"loca"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"tion\": \"NYC\"}"}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":0}"#),
        sse(
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":42}}"#,
        ),
        sse(r#"{"type":"message_stop"}"#),
    ];

    let mut s = std::pin::pin!(assemble(sse_stream(events)));
    let mut done = None;
    while let Some(ev) = s.next().await {
        if let ProviderEvent::Done { content, stop, .. } = ev {
            done = Some((content, stop));
        }
    }
    let (content, stop) = done.expect("Done event");
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content.len(), 1);
    let tu = content[0].as_any().downcast_ref::<ToolUse>().expect("tool_use block");
    assert_eq!(tu.id, "toolu_1");
    assert_eq!(tu.name, "get_weather");
    assert_eq!(tu.input, json!({"location": "NYC"}));
}

#[tokio::test]
async fn assembler_streams_thinking_deltas_and_captures_signature() {
    let events = vec![
        sse(
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-test","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}}"#,
        ),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Hmm"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":", maybe"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-zzz"}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":0}"#),
        sse(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}"#,
        ),
        sse(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null}}"#),
        sse(r#"{"type":"message_stop"}"#),
    ];

    let mut s = std::pin::pin!(assemble(sse_stream(events)));
    let mut thinking_deltas = Vec::new();
    let mut text_deltas = Vec::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Thinking(t)) => thinking_deltas.push(t),
            ProviderEvent::Delta(Delta::Text(t)) => text_deltas.push(t),
            ProviderEvent::Done { content, .. } => done = Some(content),
            ProviderEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(thinking_deltas, ["Hmm", ", maybe"]);
    assert_eq!(text_deltas, ["answer"]);
    let content = done.expect("Done event");
    assert_eq!(content.len(), 2);
    let thinking = content[0].as_any().downcast_ref::<Thinking>().expect("thinking block");
    assert_eq!(thinking.text, "Hmm, maybe");
    assert_eq!(thinking.signature.as_deref(), Some("sig-zzz"));
    let text = content[1].as_any().downcast_ref::<Text>().expect("text block");
    assert_eq!(text.text, "answer");
}

#[tokio::test]
async fn assembler_maps_in_stream_overloaded_error_to_retryable_overloaded() {
    let events =
        vec![sse(r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#)];
    let err = stream_error(assemble(sse_stream(events))).await;
    assert_eq!(err.kind, ProviderErrorKind::Overloaded);
    assert!(err.retryable());
    assert_eq!(err.status, None);
    assert!(err.message.contains("overloaded"), "{err}");
}

#[tokio::test]
async fn assembler_maps_other_in_stream_errors_to_stream() {
    let events =
        vec![sse(r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#)];
    let err = stream_error(assemble(sse_stream(events))).await;
    assert_eq!(err.kind, ProviderErrorKind::Stream);
    assert!(!err.retryable());
}

#[tokio::test]
async fn assembler_drains_text_deltas_with_helper() {
    let events = vec![
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"abc"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"def"}}"#,
        ),
        sse(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#),
        sse(r#"{"type":"message_stop"}"#),
    ];
    let (chunks, _) = drain(assemble(sse_stream(events))).await;
    assert_eq!(chunks.join(""), "abcdef");
}

// -----------------------------------------------------------------------------
// Roles, unsupported blocks, errors
// -----------------------------------------------------------------------------

/// A block type no provider knows.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Custom;

#[typetag::serde(name = "anthropic_test_custom")]
impl harness_core::Block for Custom {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn clone_box(&self) -> Box<dyn harness_core::Block> {
        Box::new(self.clone())
    }
}

fn tool_result(id: &str, content: harness_core::Content) -> Arc<Message> {
    Arc::new(Message::tool_results(vec![Box::new(ToolResult {
        id: id.into(),
        content,
        is_error: false,
    })]))
}

fn assert_unsupported(req: Request, needle: &str) {
    let err = provider().build_wire(&req).expect_err("request must be rejected");
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
    assert!(!err.retryable());
    assert!(err.message.contains(needle), "message `{}` must mention `{needle}`", err.message);
}

#[test]
fn tool_message_is_sent_with_user_role() {
    let req = request(vec![tool_result("c1", vec![Box::new(Text { text: "ok".into() })])]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["role"], "user");
    assert_eq!(v["messages"][0]["content"][0]["type"], "tool_result");
}

#[test]
fn consecutive_user_role_messages_are_sent_unmerged() {
    let req = request(vec![
        tool_result("c1", vec![Box::new(Text { text: "ok".into() })]),
        Arc::new(Message::user("next")),
    ]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    let msgs = v["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[1]["content"][0]["text"], "next");
}

#[test]
fn empty_assistant_message_is_omitted() {
    let req = request(vec![
        Arc::new(Message::user("first")),
        Arc::new(Message { role: Role::Assistant, content: Vec::new() }),
        Arc::new(Message::user("second")),
    ]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(
        v["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "first"}]},
            {"role": "user", "content": [{"type": "text", "text": "second"}]},
        ])
    );
}

#[test]
fn redacted_thinking_lowers_to_wire_block() {
    let req = request(vec![Arc::new(Message {
        role: Role::Assistant,
        content: vec![Box::new(RedactedThinking { data: "opaque".into() })],
    })]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(
        v["messages"][0]["content"][0],
        json!({"type": "redacted_thinking", "data": "opaque"})
    );
}

#[test]
fn non_text_system_block_is_unsupported() {
    let req = request(vec![Arc::new(Message {
        role: Role::System,
        content: vec![Box::new(Image { media_type: "image/png".into(), data: "AAAA".into() })],
    })]);
    assert_unsupported(req, "`image` block in a system message");
}

#[test]
fn unknown_block_is_unsupported() {
    let req =
        request(vec![Arc::new(Message { role: Role::User, content: vec![Box::new(Custom)] })]);
    assert_unsupported(req, "`anthropic_test_custom` block in a message");
}

#[test]
fn non_media_tool_result_block_is_unsupported() {
    let nested = ToolUse { id: "x".into(), name: "y".into(), input: json!({}) };
    let req = request(vec![tool_result("c1", vec![Box::new(nested)])]);
    assert_unsupported(req, "`tool_use` block in a tool result");
}

#[tokio::test]
async fn unsupported_request_errors_without_sending() {
    use harness_core::Provider;

    // Nothing listens on port 1: a request that reached the network would fail with `Transport`.
    let p = provider_at("http://127.0.0.1:1");
    let req =
        request(vec![Arc::new(Message { role: Role::User, content: vec![Box::new(Custom)] })]);
    let err = stream_error(p.complete(req)).await;
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
}

#[test]
fn http_errors_are_classified_by_status() {
    use crate::http_error;

    for (status, kind, retryable) in [
        (429, ProviderErrorKind::RateLimited, true),
        (529, ProviderErrorKind::Overloaded, true),
        (401, ProviderErrorKind::Auth, false),
        (403, ProviderErrorKind::Auth, false),
        (400, ProviderErrorKind::InvalidRequest, false),
        (404, ProviderErrorKind::InvalidRequest, false),
        (413, ProviderErrorKind::InvalidRequest, false),
        (422, ProviderErrorKind::InvalidRequest, false),
        (500, ProviderErrorKind::Server, true),
        (503, ProviderErrorKind::Server, true),
        (418, ProviderErrorKind::Other, false),
    ] {
        let err = http_error(status, r#"{"type":"error","error":{"type":"x","message":"m"}}"#);
        assert_eq!((err.kind, err.retryable(), err.status), (kind, retryable, Some(status)));
        assert!(err.message.contains(&status.to_string()), "{err}");
        assert!(err.message.contains(r#""message":"m""#), "body missing from: {err}");
    }
}

#[test]
fn overloaded_error_body_is_overloaded_whatever_the_status() {
    let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    let err = crate::http_error(500, body);
    assert_eq!(err.kind, ProviderErrorKind::Overloaded);
    assert!(err.retryable());
}

#[test]
fn http_error_body_is_truncated() {
    let body = format!("  x{}  ", "é".repeat(crate::MAX_ERROR_BODY_LEN));
    let err = crate::http_error(400, &body);
    let expected = format!("http 400: x{}…", "é".repeat(crate::MAX_ERROR_BODY_LEN / 2 - 1));
    assert_eq!(err.message, expected);
}

// -----------------------------------------------------------------------------
// Streaming assembler: stop reasons, usage, loud failure
// -----------------------------------------------------------------------------

const MESSAGE_START: &str = r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"claude-test","usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":7,"cache_creation_input_tokens":3}}}"#;

async fn stream_error(
    s: impl futures::Stream<Item = ProviderEvent>,
) -> harness_core::ProviderError {
    let mut s = std::pin::pin!(s);
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Error(e) => return e,
            ProviderEvent::Done { .. } => panic!("expected an error, got Done"),
            ProviderEvent::Delta(_) => {}
        }
    }
    panic!("stream ended without an error");
}

async fn done(
    s: impl futures::Stream<Item = ProviderEvent>,
) -> (harness_core::Content, harness_core::StopReason, harness_core::Usage) {
    let mut s = std::pin::pin!(s);
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Done { content, stop, usage } => return (content, stop, usage),
            ProviderEvent::Error(e) => panic!("unexpected error: {e}"),
            ProviderEvent::Delta(_) => {}
        }
    }
    panic!("stream ended without Done");
}

fn stop_events(stop_reason: &str) -> Vec<eventsource_stream::Event> {
    vec![
        sse(MESSAGE_START),
        sse(&format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop_reason}"}}}}"#)),
        sse(r#"{"type":"message_stop"}"#),
    ]
}

#[tokio::test]
async fn assembler_maps_every_stop_reason() {
    use harness_core::StopReason;

    for (wire, expected) in [
        ("end_turn", StopReason::EndTurn),
        ("tool_use", StopReason::ToolUse),
        ("max_tokens", StopReason::MaxTokens),
        ("stop_sequence", StopReason::StopSequence),
        ("refusal", StopReason::Refusal),
        ("pause_turn", StopReason::Pause),
        (
            "model_context_window_exceeded",
            StopReason::Other("model_context_window_exceeded".into()),
        ),
    ] {
        let (_, stop, _) = done(assemble(sse_stream(stop_events(wire)))).await;
        assert_eq!(stop, expected, "{wire}");
    }
}

#[tokio::test]
async fn assembler_errors_when_stream_ends_without_stop_reason() {
    let events = vec![sse(MESSAGE_START), sse(r#"{"type":"message_stop"}"#)];
    let err = stream_error(assemble(sse_stream(events))).await;
    assert_eq!(err.kind, ProviderErrorKind::Stream);
    assert!(err.message.contains("stop_reason"), "{err}");
}

#[tokio::test]
async fn assembler_merges_usage_across_start_and_delta() {
    let events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42,"cache_read_input_tokens":9}}"#,
        ),
        sse(r#"{"type":"message_stop"}"#),
    ];
    let (_, _, usage) = done(assemble(sse_stream(events))).await;
    assert_eq!(
        usage,
        harness_core::Usage {
            input_tokens: 10,
            output_tokens: 42,
            cache_read_input_tokens: 9,
            cache_creation_input_tokens: 3,
        }
    );
}

#[tokio::test]
async fn assembler_assembles_redacted_thinking() {
    let mut events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":0}"#),
    ];
    events.extend(stop_events("end_turn").into_iter().skip(1));
    let (content, _, _) = done(assemble(sse_stream(events))).await;
    let block = content[0].as_any().downcast_ref::<RedactedThinking>().expect("redacted_thinking");
    assert_eq!(block.data, "opaque");
}

#[tokio::test]
async fn assembler_keeps_start_input_when_no_json_deltas_follow() {
    let mut events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"now","input":{}}}"#,
        ),
    ];
    events.extend(stop_events("tool_use").into_iter().skip(1));
    let (content, _, _) = done(assemble(sse_stream(events))).await;
    let tu = content[0].as_any().downcast_ref::<ToolUse>().expect("tool_use");
    assert_eq!(tu.input, json!({}));
}

#[tokio::test]
async fn assembler_errors_on_unknown_content_block_type() {
    let events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"s","name":"web_search","input":{}}}"#,
        ),
    ];
    let err = stream_error(assemble(sse_stream(events))).await;
    assert_eq!(err.kind, ProviderErrorKind::Stream);
    assert!(err.message.contains("server_tool_use"), "{err}");
}

#[tokio::test]
async fn assembler_rejects_input_only_blocks_in_output() {
    let events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}}"#,
        ),
    ];
    let err = stream_error(assemble(sse_stream(events))).await;
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
}

#[tokio::test]
async fn assembler_errors_on_delta_that_does_not_match_its_block() {
    let events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        ),
    ];
    let err = stream_error(assemble(sse_stream(events))).await;
    assert_eq!(err.kind, ProviderErrorKind::Stream);
}

#[tokio::test]
async fn assembler_errors_on_delta_for_unstarted_block() {
    let events = vec![
        sse(MESSAGE_START),
        sse(r#"{"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"x"}}"#),
    ];
    let err = stream_error(assemble(sse_stream(events))).await;
    assert!(err.message.contains("unstarted block 3"), "{err}");
}

#[tokio::test]
async fn http_error_includes_status_and_response_body_but_not_request() {
    use harness_core::Provider;

    let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    let (url, server) = harness_testing::serve_once("529 Overloaded", body).await;
    let p = provider_at(&url);
    let secret = "request-only-text";
    let err = stream_error(p.complete(request(vec![Arc::new(Message::user(secret))]))).await;
    server.await.unwrap();
    assert_eq!(err.kind, ProviderErrorKind::Overloaded);
    assert_eq!(err.status, Some(529));
    assert!(err.retryable());
    assert!(err.message.contains("busy"), "{err}");
    assert!(!err.message.contains(secret), "request body leaked into: {err}");
}

async fn request_head(p: Anthropic, server: tokio::task::JoinHandle<String>) -> String {
    use harness_core::Provider;

    let _ = stream_error(p.complete(request(vec![Arc::new(Message::user("hi"))]))).await;
    let raw = server.await.unwrap();
    raw[..raw.find("\r\n\r\n").unwrap()].to_ascii_lowercase()
}

#[tokio::test]
async fn api_key_requests_send_anthropic_version() {
    let (url, server) = harness_testing::serve_once("400 Bad Request", "{}").await;
    let head = request_head(provider_at(&url), server).await;
    assert!(head.contains("\r\nanthropic-version: 2023-06-01"), "{head}");
    assert!(head.contains("\r\nx-api-key: test"), "{head}");
}

#[tokio::test]
async fn auth_token_requests_send_anthropic_version() {
    let (url, server) = harness_testing::serve_once("400 Bad Request", "{}").await;
    let p = Anthropic::builder()
        .auth_token("tok")
        .default_model("claude-test")
        .base_url(&url)
        .build()
        .unwrap();
    let head = request_head(p, server).await;
    assert!(head.contains("\r\nanthropic-version: 2023-06-01"), "{head}");
    assert!(head.contains("\r\nauthorization: bearer tok"), "{head}");
    assert!(!head.contains("x-api-key"), "{head}");
}

#[tokio::test]
async fn assembler_skips_unknown_event_types() {
    let events = vec![
        sse(MESSAGE_START),
        sse(r#"{"type":"some_future_event","payload":{"x":1}}"#),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}"#,
        ),
        sse(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#),
        sse(r#"{"type":"message_stop"}"#),
    ];
    let (content, _, _) = done(assemble(sse_stream(events))).await;
    assert_eq!(content[0].as_any().downcast_ref::<Text>().expect("text").text, "hi");
}

#[test]
fn sse_transport_errors_are_retryable_transport_and_parse_errors_are_stream() {
    use eventsource_stream::EventStreamError;

    let err = crate::sse_error(EventStreamError::Transport("connection reset"));
    assert_eq!((err.kind, err.retryable()), (ProviderErrorKind::Transport, true));

    let utf8 = String::from_utf8(vec![0xff]).unwrap_err();
    let err = crate::sse_error(EventStreamError::<&str>::Utf8(utf8));
    assert_eq!((err.kind, err.retryable()), (ProviderErrorKind::Stream, false));
}

#[tokio::test]
async fn assembler_passes_classified_sse_errors_through() {
    let events = futures::stream::iter(vec![
        Ok(sse(MESSAGE_START)),
        Err(harness_core::ProviderError::transport("reset")),
    ]);
    let err = stream_error(assemble(events)).await;
    assert_eq!(err.kind, ProviderErrorKind::Transport);
}

// -----------------------------------------------------------------------------
// Malformed tool calls
// -----------------------------------------------------------------------------

fn tool_use_events(start: serde_json::Value, partial_json: &str) -> Vec<eventsource_stream::Event> {
    let start = json!({"type": "content_block_start", "index": 0, "content_block": start});
    let delta = json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "input_json_delta", "partial_json": partial_json}});
    let mut events = vec![sse(MESSAGE_START), sse(&start.to_string()), sse(&delta.to_string())];
    events.extend(stop_events("tool_use").into_iter().skip(1));
    events
}

#[tokio::test]
async fn assembler_keeps_input_that_is_not_an_object_as_the_raw_string() {
    for raw in [r#"{"text": "unterminated"#, "[1, 2]"] {
        let start = json!({"type": "tool_use", "id": "t", "name": "echo", "input": {}});
        let (content, _, _) = done(assemble(sse_stream(tool_use_events(start, raw)))).await;
        let tu = content[0].as_any().downcast_ref::<ToolUse>().expect("tool_use");
        assert_eq!(tu.input, json!(raw), "{raw}");
    }
}

#[tokio::test]
async fn assembler_errors_on_a_tool_use_without_an_id() {
    for start in [
        json!({"type": "tool_use", "name": "echo", "input": {}}),
        json!({"type": "tool_use", "id": "", "name": "echo", "input": {}}),
    ] {
        let err = stream_error(assemble(sse_stream(tool_use_events(start.clone(), "{}")))).await;
        assert_eq!(err.kind, ProviderErrorKind::Stream, "{start}");
    }
}

#[test]
fn raw_tool_input_is_sent_wrapped_in_an_object() {
    let raw = r#"{"text": "unterminated"#;
    let tu = ToolUse { id: "t".into(), name: "echo".into(), input: json!(raw) };
    let req =
        request(vec![Arc::new(Message { role: Role::Assistant, content: vec![Box::new(tu)] })]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["content"][0]["input"], json!({"raw_arguments": raw}));
}

// -----------------------------------------------------------------------------
// Model params, builder, and environment
// -----------------------------------------------------------------------------

#[test]
fn stop_and_extra_params_are_sent() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params.stop = vec!["END".into()];
    req.params.extra.insert("top_k".into(), json!(5));
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["stop_sequences"], json!(["END"]));
    assert_eq!(v["top_k"], 5);
}

#[test]
fn extra_param_naming_a_provider_field_is_unsupported() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params.extra.insert("stream".into(), json!(false));
    assert_unsupported(req, "`stream`");
}

#[test]
fn fields_lists_every_serialized_field() {
    let mut req = request(vec![Arc::new(Message::system("s")), Arc::new(Message::user("hi"))]);
    req.tools.push(ToolSpec {
        output_schema: None,
        name: "t".into(),
        description: "d".into(),
        schema: json!({}),
    });
    req.params = ModelParams {
        temperature: Some(0.5),
        tool_choice: Some(ToolChoice::Auto),
        stop: vec!["x".into()],
        ..ModelParams::default()
    };
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    let mut fields = wire::Request::FIELDS.to_vec();
    keys.sort();
    fields.sort();
    assert_eq!(keys, fields);
}

#[test]
fn build_requires_a_credential_and_a_model() {
    use crate::BuildError;
    let err = Anthropic::builder().default_model("m").build().unwrap_err();
    assert!(matches!(err, BuildError::MissingCredential), "{err}");
    let err = Anthropic::builder().api_key("k").build().unwrap_err();
    assert!(matches!(err, BuildError::MissingModel), "{err}");
    assert!(Anthropic::builder().auth_token("t").default_model("m").build().is_ok());
}

#[test]
fn debug_output_redacts_the_credential() {
    let p = Anthropic::builder().api_key("sk-secret").default_model("m").build().unwrap();
    assert!(!format!("{p:?}").contains("sk-secret"));
}

fn from_vars(vars: &[(&str, &str)]) -> Result<crate::AnthropicBuilder, crate::BuildError> {
    let vars: std::collections::HashMap<String, String> =
        vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    crate::AnthropicBuilder::from_vars(|name| Ok(vars.get(name).cloned()))
}

#[test]
fn from_env_reads_the_conventional_variables() {
    let p = from_vars(&[("ANTHROPIC_API_KEY", "k"), ("ANTHROPIC_BASE_URL", "http://x")])
        .unwrap()
        .default_model("m")
        .build()
        .unwrap();
    assert!(matches!(&p.credential, crate::Credential::ApiKey(k) if k == "k"));
    assert_eq!(p.base_url, "http://x");

    let p = from_vars(&[("ANTHROPIC_AUTH_TOKEN", "t"), ("ANTHROPIC_API_KEY", "")])
        .unwrap()
        .default_model("m")
        .build()
        .unwrap();
    assert!(matches!(&p.credential, crate::Credential::AuthToken(t) if t == "t"));
    assert_eq!(p.base_url, crate::DEFAULT_BASE_URL);
}

#[test]
fn from_env_rejects_two_credentials_and_leaves_missing_ones_to_build() {
    let conflict = from_vars(&[("ANTHROPIC_API_KEY", "k"), ("ANTHROPIC_AUTH_TOKEN", "t")]);
    let Err(err) = conflict else { panic!("two credentials must be rejected") };
    assert!(matches!(err, crate::BuildError::ConflictingCredentials), "{err}");
    let err = from_vars(&[]).unwrap().default_model("m").build().unwrap_err();
    assert!(matches!(err, crate::BuildError::MissingCredential), "{err}");
}

#[test]
fn split_reversed_results_preserve_ids_errors_and_canonical_json_media() {
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";
    let domain = json!({"count":3,"items":[1,2]});
    let literal = "{\"literal\":true}";
    let mut media = harness_core::json_content(domain.clone()).unwrap();
    media.push(Box::new(Image { media_type: "image/png".into(), data: PNG.into() }));
    let messages = vec![
        Arc::new(Message::user("go")),
        Arc::new(Message::new(
            Role::Assistant,
            ["a", "b", "c"]
                .into_iter()
                .map(|id| {
                    Box::new(ToolUse { id: id.into(), name: "echo".into(), input: json!({}) })
                        as Box<dyn harness_core::Block>
                })
                .collect(),
        )),
        Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: "c".into(),
            content: harness_core::text_content("denied"),
            is_error: true,
        })])),
        Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: "b".into(),
            content: media,
            is_error: false,
        })])),
        Arc::new(Message::tool_results(vec![Box::new(ToolResult {
            id: "a".into(),
            content: harness_core::text_content(literal),
            is_error: false,
        })])),
    ];
    harness_testing::check_tool_pairing(&messages).unwrap();
    let original = serde_json::to_value(&messages).unwrap();
    let req = request(messages);
    let wire = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    let sent = wire["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 5);
    let calls: Vec<_> = sent[1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["id"].as_str().unwrap())
        .collect();
    assert_eq!(calls, ["a", "b", "c"]);
    let ids: Vec<_> = sent[2..]
        .iter()
        .map(|message| {
            assert_eq!(message["role"], "user");
            assert_eq!(message["content"].as_array().unwrap().len(), 1);
            assert_eq!(message["content"][0]["type"], "tool_result");
            message["content"][0]["tool_use_id"].as_str().unwrap()
        })
        .collect();
    assert_eq!(ids, ["c", "b", "a"]);
    let denied = &sent[2]["content"][0];
    assert_eq!(denied["is_error"], true);
    assert_eq!(denied["content"][0]["text"], "denied");
    let mixed = &sent[3]["content"][0];
    assert_eq!(mixed["is_error"], false);
    assert_eq!(mixed["content"].as_array().unwrap().len(), 2);
    assert_eq!(mixed["content"][0]["text"], domain.to_string());
    assert_eq!(mixed["content"][1]["source"]["data"], PNG);
    assert_eq!(mixed["content"][1]["source"]["media_type"], "image/png");
    assert_eq!(sent[4]["content"][0]["content"][0]["text"], literal);
    assert_eq!(
        serde_json::to_value(&req.messages).unwrap(),
        original,
        "wire conversion cannot mutate canonical history"
    );
}

#[test]
fn canonical_json_null_is_preserved_on_the_wire() {
    let req = request(vec![Arc::new(Message::tool_results(vec![Box::new(ToolResult {
        id: "t".into(),
        content: harness_core::json_content(serde_json::Value::Null).unwrap(),
        is_error: false,
    })]))]);
    let wire = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(wire["messages"][0]["content"][0]["content"][0]["text"], "null");
}
