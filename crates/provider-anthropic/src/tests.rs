//! Tests for the Anthropic provider.
//!
//! Three layers:
//! - Round-trip the wire types through serde (Request, StreamEvent, ContentBlock).
//! - Drive the streaming assembler with a canned sequence of SSE events.
//! - Round-trip the provider-agnostic `Request` → `wire::Request` via `build_wire`.

use std::sync::Arc;

use futures::stream::StreamExt;
use futures::stream::{self};
use harness_core::ModelParams;
use harness_core::content::Image;
use harness_core::content::Message;
use harness_core::content::Role;
use harness_core::content::Text;
use harness_core::content::ToolResult;
use harness_core::content::ToolUse;
use harness_core::provider::Delta;
use harness_core::provider::ProviderEvent;
use harness_core::provider::Request;
use harness_core::provider::ToolChoice;
use harness_core::provider::ToolSpec;
use serde_json::json;

use crate::Anthropic;
use crate::Thinking;
use crate::streaming::assemble;
use crate::wire::ContentBlock;
use crate::wire::ContentDelta;
use crate::wire::ImageSource;
use crate::wire::Mode;
use crate::wire::Named as NamedTool;
use crate::wire::StreamEvent;
use crate::wire::ToolKind;
use crate::wire::{self};

fn provider() -> Arc<Anthropic> {
    Anthropic::builder().api_key("test").default_model("claude-test").build()
}

fn request(messages: Vec<Arc<Message>>) -> Request {
    Request { messages, tools: Vec::new(), params: ModelParams::default() }
}

/// Build a Stream<Result<Event, _>> for feeding the assembler in tests.
fn sse_stream(
    events: Vec<eventsource_stream::Event>,
) -> impl futures::Stream<Item = Result<eventsource_stream::Event, String>> {
    stream::iter(events.into_iter().map(Ok::<_, String>))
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
) -> (Vec<String>, Option<harness_core::provider::Usage>) {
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
            role: "user".into(),
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }],
        tools: vec![],
        temperature: None,
        stream: true,
        tool_choice: None,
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
        tool_choice: Some(wire::ToolChoice::Mode(Mode::Any)),
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["tool_choice"], "any");

    let req = wire::Request {
        tool_choice: Some(wire::ToolChoice::Named(NamedTool {
            kind: ToolKind::Tool,
            name: "search".into(),
        })),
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
            usage: wire::Usage { input_tokens: 12, output_tokens: 1 },
        },
    };
    let v = serde_json::to_value(&ev).unwrap();
    assert_eq!(v["type"], "message_start");
    assert_eq!(v["message"]["usage"]["input_tokens"], 12);
    let back: StreamEvent = serde_json::from_value(v).unwrap();
    if let StreamEvent::MessageStart { message } = back {
        assert_eq!(message.usage.input_tokens, 12);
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
        role: Role::USER,
        content: vec![
            Box::new(Text { text: "what is this?".into() }),
            Box::new(Image { media_type: "image/png".into(), data: "AAAA".into() }),
        ],
    })]);
    let wire = p.build_wire(&req);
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
    let wire = p.build_wire(&req);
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
    let wire = p.build_wire(&req);
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["system"], "be brief.\n\nuse lowercase.");
}

#[test]
fn tool_use_survives_round_trip() {
    let p = provider();
    let req = request(vec![Arc::new(Message {
        role: Role::ASSISTANT,
        content: vec![Box::new(ToolUse {
            id: "c1".into(),
            name: "search".into(),
            input: json!({"q": "rust"}),
        })],
    })]);
    let wire = p.build_wire(&req);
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
        role: Role::TOOL,
        content: vec![Box::new(ToolResult {
            id: "c1".into(),
            is_error: true,
            content: vec![Box::new(Text { text: "boom".into() })],
        })],
    })]);
    let wire = p.build_wire(&req);
    let v = serde_json::to_value(&wire).unwrap();
    let block = &v["messages"][0]["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["tool_use_id"], "c1");
    assert_eq!(block["is_error"], true);
    assert_eq!(block["content"][0]["text"], "boom");
}

#[test]
fn thinking_block_with_signature_serializes_signature_top_level() {
    use serde_json::Map;
    let p = provider();
    let mut extra = Map::new();
    extra.insert("signature".into(), json!("sig-abc"));
    let req = request(vec![Arc::new(Message {
        role: Role::ASSISTANT,
        content: vec![Box::new(Thinking { text: "considering options".into(), extra })],
    })]);
    let wire = p.build_wire(&req);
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
        tools: vec![ToolSpec { name: "search".into(), schema: json!({"type": "object"}) }],
        params: ModelParams { tool_choice: Some(ToolChoice::Required), ..ModelParams::default() },
    };
    let wire = p.build_wire(&req);
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["tool_choice"], "any");
    assert_eq!(v["tools"][0]["name"], "search");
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
    let wire = p.build_wire(&req);
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["tool_choice"]["type"], "tool");
    assert_eq!(v["tool_choice"]["name"], "search");
}

// -----------------------------------------------------------------------------
// Streaming assembler
// -----------------------------------------------------------------------------

#[tokio::test]
async fn assembler_emits_text_deltas_and_done() {
    use harness_core::provider::StopReason;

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
    use harness_core::provider::StopReason;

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
async fn assembler_captures_thinking_signature() {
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
    let mut done = None;
    while let Some(ev) = s.next().await {
        if let ProviderEvent::Done { content, .. } = ev {
            done = Some(content);
        }
    }
    let content = done.expect("Done event");
    assert_eq!(content.len(), 2);
    let thinking = content[0].as_any().downcast_ref::<Thinking>().expect("thinking block");
    assert_eq!(thinking.text, "Hmm, maybe");
    assert_eq!(thinking.extra["signature"], json!("sig-zzz"));
    let text = content[1].as_any().downcast_ref::<Text>().expect("text block");
    assert_eq!(text.text, "answer");
}

#[tokio::test]
async fn assembler_yields_error_on_sse_error_event() {
    let events =
        vec![sse(r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#)];
    let mut s = std::pin::pin!(assemble(sse_stream(events)));
    let mut got = None;
    while let Some(ev) = s.next().await {
        if let ProviderEvent::Error(msg) = ev {
            got = Some(msg);
            break;
        }
    }
    assert_eq!(got.as_deref(), Some("overloaded"));
}

#[tokio::test]
async fn assembler_drains_text_deltas_with_helper() {
    let events = vec![
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"abc"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"def"}}"#,
        ),
        sse(r#"{"type":"message_stop"}"#),
    ];
    let (chunks, _) = drain(assemble(sse_stream(events))).await;
    assert_eq!(chunks.join(""), "abcdef");
}
