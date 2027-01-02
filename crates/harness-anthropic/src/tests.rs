//! Tests for the Anthropic provider.
//!
//! Three layers:
//! - Round-trip the wire types through serde (Request, StreamEvent, ContentBlock).
//! - Drive the streaming assembler with a canned sequence of SSE events.
//! - Round-trip the provider-agnostic `ModelRequest` → `wire::Request` via `build_wire`.

use std::sync::Arc;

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

use crate::Anthropic;
use crate::AnthropicBuilder;
use crate::streaming::Reply;
use crate::wire::ContentBlock;
use crate::wire::ContentDelta;
use crate::wire::MediaSource;
use crate::wire::StreamEvent;
use crate::wire::{self};

fn provider() -> Anthropic {
    Anthropic::builder().api_key("test").model("claude-test").max_tokens(4096).build().unwrap()
}

fn provider_at(url: &str) -> Anthropic {
    Anthropic::builder()
        .api_key("test")
        .model("claude-test")
        .max_tokens(4096)
        .base_url(url)
        .build()
        .unwrap()
}

#[test]
fn model_is_the_builders() {
    use harness_core::Provider;
    assert_eq!(provider().model(), "claude-test");
}

fn request(messages: Vec<Arc<Message>>) -> ModelRequest {
    ModelRequest { messages, tools: Vec::new(), params: ModelParams::default() }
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

fn sse(data: &str) -> String {
    data.to_string()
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
        source: MediaSource::Base64 { media_type: "image/png".into(), data: "AAAA".into() },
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

#[test]
fn max_tokens_is_the_builders() {
    let req = request(vec![Arc::new(Message::user("hi"))]);
    let max = u64::from(u32::MAX) + 1;
    let p = Anthropic::builder().api_key("test").model("claude-test").max_tokens(max).build();
    let v = serde_json::to_value(p.unwrap().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["max_tokens"], max);
}

#[test]
fn user_image_emits_base64_source_block() {
    let p = provider();
    let req = request(vec![Arc::new(Message::new(
        Role::User,
        vec![
            Block::text("what is this?"),
            Block::Image(Image::new(Source::Inline {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            })),
        ],
    ))]);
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

/// The roles and text of the messages `provider` sends for `messages`, and its `system` field.
fn sent_text(provider: &Anthropic, messages: Vec<Arc<Message>>) -> (Option<String>, Vec<String>) {
    let wire = provider.build_wire(&request(messages)).unwrap();
    let text = |b: &ContentBlock| match b {
        ContentBlock::Text { text } => text.clone(),
        other => format!("{other:?}"),
    };
    let messages = wire.messages.iter().map(|m| {
        let content: Vec<String> = m.content.iter().map(text).collect();
        format!("{:?}: {}", m.role, content.join(" "))
    });
    (wire.system, messages.collect())
}

/// The API takes a system message only after a user message, and before an assistant message or at
/// the end. Between the same two assistant messages it takes the place it keeps once a reply
/// follows, so what comes before that reply does not change.
#[test]
fn a_later_system_message_is_sent_after_the_user_messages_around_it() {
    let user = |text: &str| Arc::new(Message::user(text));
    let system = |text: &str| Arc::new(Message::system(text));
    let reply = |text: &str| assistant(vec![Block::text(text)]);
    let history = vec![
        system("a"),
        system("b"),
        user("1"),
        system("c"),
        user("2"),
        system("d"),
        reply("3"),
        system("e"),
        user("4"),
    ];
    let start = ["User: 1", "User: 2", "System: c", "System: d"];
    assert_eq!(
        sent_text(&provider(), history[..6].to_vec()),
        (Some("a\n\nb".into()), start.map(String::from).to_vec())
    );
    let sent = [&start[..], &["Assistant: 3", "User: 4", "System: e"]].concat();
    assert_eq!(sent_text(&provider(), history.clone()).1, sent);

    let older = |builder: AnthropicBuilder| builder.api_key("k").max_tokens(1).build().unwrap();
    for provider in [
        older(Anthropic::builder().model("claude-opus-4-7")),
        older(Anthropic::builder().model("claude-test").system_messages_in_place(false)),
    ] {
        let sent = ["User: 1", "User: 2", "Assistant: 3", "User: 4"].map(String::from).to_vec();
        let system = Some("a\n\nb\n\nc\n\nd\n\ne".into());
        assert_eq!(sent_text(&provider, history.clone()), (system, sent));
    }
}

#[test]
fn a_system_message_with_no_user_message_to_follow_is_sent_as_one() {
    let user = Arc::new(Message::user("q"));
    let system = Arc::new(Message::system("note"));
    let reply = assistant(vec![Block::text("a")]);
    let (_, sent) = sent_text(&provider(), vec![user.clone(), reply, system.clone()]);
    assert_eq!(sent.last().unwrap(), "User: note");

    let data = json!({"tool_use_id": "srvtoolu_1", "content": []});
    let result = harness_core::Custom::new("web_search_tool_result", data).unwrap();
    let paused = assistant(vec![Block::Custom(result)]);
    let (_, sent) = sent_text(&provider(), vec![user, paused, system]);
    assert_eq!(sent.last().unwrap(), "System: note");
}

/// The models are those of the API's documentation of system messages among the others.
#[test]
fn the_name_of_the_model_says_whether_it_takes_system_messages() {
    for model in [
        "claude-fable-5-2",
        "claude-mythos-5",
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-opus-5-20270101",
        "claude-opus-5-6",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-haiku-6",
        "us.anthropic.claude-opus-5-6-v1:0",
        "anthropic/claude-opus-4.8",
        "claude-saga-1",
    ] {
        assert!(crate::takes_system_messages(model), "{model}");
    }
    for model in [
        "claude-opus-4-7",
        "claude-opus-4-20250514",
        "claude-sonnet-5",
        "claude-sonnet-5-20260801",
        "claude-sonnet-4-5@20250929",
        "claude-haiku-4-5",
        "claude-mythos-preview",
        "claude-3-7-sonnet-latest",
        "claude-2.1",
        "anthropic.claude-v2",
        "claude-instant-1.2",
        "another-model",
    ] {
        assert!(!crate::takes_system_messages(model), "{model}");
    }
}

/// The signature of a thinking block covers the text before it in its own message, blank or not.
#[test]
fn thinking_after_text_that_is_left_out_is_left_out() {
    let thinking = |text: &str| {
        Block::Thinking(Thinking {
            text: text.into(),
            signature: Some(format!("signed {text}")),
            ..Default::default()
        })
    };
    let redacted = Block::RedactedThinking(RedactedThinking { data: "r".into(), api: None });
    let content =
        vec![thinking("1"), Block::text("\n\n"), thinking("2"), redacted, Block::text("a")];
    let messages = messages_sent(vec![Arc::new(Message::user("q")), assistant(content)]);
    assert_eq!(
        messages[1]["content"],
        json!([
            {"type": "thinking", "thinking": "1", "signature": "signed 1"},
            {"type": "text", "text": "a"},
        ])
    );
}

/// The API takes tool use ids matching `^[a-zA-Z0-9_-]+$`; servers behind other APIs give others.
#[test]
fn a_tool_use_id_the_api_does_not_take_is_escaped_in_the_call_and_its_result() {
    for (id, sent) in [
        ("toolu_01-a", "toolu_01-a"),
        ("functions.echo:0", "functions_2e_echo_3a_0"),
        ("é", "_e9_"),
        ("", "_"),
    ] {
        let messages = messages_sent(vec![
            Arc::new(Message::user("q")),
            assistant(vec![call(id)]),
            tool_result(id, ok()),
        ]);
        assert_eq!(messages[1]["content"][0]["id"], sent);
        assert_eq!(messages[2]["content"][0]["tool_use_id"], sent);
    }
    let calls = |a, b| request(vec![assistant(vec![call(a), call(b)])]);
    assert_unsupported(calls("a.b", "a_2e_b"), "`a.b`");
    assert_unsupported(calls("a.2e_b", "a_2e.b"), "is another call's");
}

#[test]
fn tool_use_survives_round_trip() {
    let p = provider();
    let req = request(vec![Arc::new(Message::new(
        Role::Assistant,
        vec![Block::ToolUse(ToolUse {
            id: "c1".into(),
            name: "search".into(),
            input: json!({"q": "rust"}),
        })],
    ))]);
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
    let req = request(vec![Arc::new(Message::new(
        Role::Tool,
        vec![Block::ToolResult(ToolResult {
            id: "c1".into(),
            is_error: true,
            content: vec![Block::text("boom")],
            error_kind: None,
        })],
    ))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let block = &v["messages"][0]["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["tool_use_id"], "c1");
    assert_eq!(block["is_error"], true);
    assert_eq!(block["content"][0]["text"], "boom");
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
fn thinking_block_with_signature_serializes_signature_top_level() {
    let p = provider();
    let req = request(vec![Arc::new(Message::new(
        Role::Assistant,
        vec![Block::Thinking(Thinking {
            text: "considering options".into(),
            signature: Some("sig-abc".into()),
            ..Default::default()
        })],
    ))]);
    let wire = p.build_wire(&req).unwrap();
    let v = serde_json::to_value(&wire).unwrap();
    let block = &v["messages"][0]["content"][0];
    assert_eq!(block["type"], "thinking");
    assert_eq!(block["thinking"], "considering options");
    assert_eq!(block["signature"], "sig-abc");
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
fn tool_choice_required_serializes_as_any() {
    let p = provider();
    let req = ModelRequest {
        messages: vec![],
        tools: vec![ToolSpec {
            name: "search".into(),
            description: "Search the web.".into(),
            input_schema: json!({"type": "object"}),
        }],
        params: ModelParams { tool_choice: ToolChoice::Required, ..ModelParams::default() },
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
    assert_eq!(v["tool_choice"]["type"], "tool");
    assert_eq!(v["tool_choice"]["name"], "search");
}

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

    let mut s = std::pin::pin!(assemble(events));
    let mut chunks = Vec::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Text(t)) => chunks.push(t),
            ProviderEvent::Usage(_) => {}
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

    let received: Vec<_> = assemble(events).collect().await;
    assert_eq!(
        tool_input_deltas(&received),
        [
            ("toolu_1".into(), "get_weather".into(), r#"{"loca"#.into()),
            ("toolu_1".into(), "get_weather".into(), r#"tion": "NYC"}"#.into()),
        ]
    );
    let Some(ProviderEvent::Done { content, stop, .. }) = received.into_iter().last() else {
        panic!("expected Done last");
    };
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content.len(), 1);
    let tu = content[0].as_tool_use().expect("tool_use block");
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
        sse(r#"{"type":"content_block_stop","index":1}"#),
        sse(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null}}"#),
        sse(r#"{"type":"message_stop"}"#),
    ];

    let mut s = std::pin::pin!(assemble(events));
    let mut thinking_deltas = Vec::new();
    let mut text_deltas = Vec::new();
    let mut done = None;
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Thinking(t)) => thinking_deltas.push(t),
            ProviderEvent::Delta(Delta::Text(t)) => text_deltas.push(t),
            ProviderEvent::Delta(Delta::ToolInput { .. }) | ProviderEvent::Usage(_) => {}
            ProviderEvent::Done { content, .. } => done = Some(content),
            ProviderEvent::Error(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(thinking_deltas, ["Hmm", ", maybe"]);
    assert_eq!(text_deltas, ["answer"]);
    let content = done.expect("Done event");
    assert_eq!(content.len(), 2);
    let thinking = content[0].as_thinking().expect("thinking block");
    assert_eq!(thinking.text, "Hmm, maybe");
    assert_eq!(thinking.signature.as_deref(), Some("sig-zzz"));
    let text = content[1].as_text().expect("text block");
    assert_eq!(text.text, "answer");
}

#[tokio::test]
async fn assembler_maps_in_stream_overloaded_error_to_retryable_overloaded() {
    let events =
        vec![sse(r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#)];
    let err = stream_error(assemble(events)).await;
    assert_eq!(err.kind, ProviderErrorKind::Overloaded);
    assert!(err.is_retryable());
    assert_eq!(err.status, None);
    assert_eq!((err.code(), err.detail()), (Some("overloaded_error"), Some("overloaded")));
}

#[tokio::test]
async fn in_stream_errors_have_the_kind_they_would_have_as_a_response() {
    for (kind, expected) in [
        ("rate_limit_error", ProviderErrorKind::RateLimited),
        ("api_error", ProviderErrorKind::Server),
        ("timeout_error", ProviderErrorKind::Server),
        ("authentication_error", ProviderErrorKind::Auth),
        ("permission_error", ProviderErrorKind::Auth),
        ("invalid_request_error", ProviderErrorKind::InvalidRequest),
        ("not_found_error", ProviderErrorKind::InvalidRequest),
        ("request_too_large", ProviderErrorKind::ContextOverflow),
        ("some_future_error", ProviderErrorKind::Stream),
    ] {
        let event = json!({"type": "error", "error": {"type": kind, "message": "why"}});
        let err = stream_error(assemble(vec![sse(&event.to_string())])).await;
        assert_eq!(err.kind, expected, "{kind}");
        assert_eq!((err.code(), err.detail()), (Some(kind), Some("why")));
    }
}

#[tokio::test]
async fn a_spend_limit_is_not_retryable() {
    let body = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "m",
        "details": {"error_code": "enforced_spend_limit_reached"}}})
    .to_string();
    assert!(!http_error(429, &body).is_retryable());
    assert!(!stream_error(assemble(vec![body])).await.is_retryable());
}

#[tokio::test]
async fn assembler_drains_text_deltas_with_helper() {
    let events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"abc"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"def"}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":0}"#),
        sse(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#),
        sse(r#"{"type":"message_stop"}"#),
    ];
    let (chunks, _) = drain(assemble(events)).await;
    assert_eq!(chunks.join(""), "abcdef");
}

/// An application's block, which no provider knows.
fn custom() -> Block {
    Block::Custom(harness_core::Custom::new("test.custom", json!({})).unwrap())
}

fn tool_result(id: &str, content: harness_core::Content) -> Arc<Message> {
    Arc::new(Message::tool_results(vec![ToolResult {
        id: id.into(),
        content,
        is_error: false,
        error_kind: None,
    }]))
}

fn assert_unsupported(req: ModelRequest, needle: &str) {
    let err = provider().build_wire(&req).expect_err("request must be rejected");
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
    assert!(!err.is_retryable());
    assert!(err.message.contains(needle), "message `{}` must mention `{needle}`", err.message);
}

#[test]
fn tool_message_is_sent_with_user_role() {
    let req = request(vec![tool_result("c1", vec![Block::text("ok")])]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][0]["role"], "user");
    assert_eq!(v["messages"][0]["content"][0]["type"], "tool_result");
}

#[test]
fn json_tool_result_is_sent_as_its_json_text() {
    let json = harness_core::Json { value: json!({"sum": 5}) };
    let req = request(vec![tool_result("c1", vec![Block::Json(json)])]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    let content = &v["messages"][0]["content"][0]["content"][0];
    assert_eq!(content["type"], "text");
    assert_eq!(content["text"], r#"{"sum":5}"#);
}

#[test]
fn consecutive_user_role_messages_are_sent_unmerged() {
    let req =
        request(vec![tool_result("c1", vec![Block::text("ok")]), Arc::new(Message::user("next"))]);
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
        Arc::new(Message::new(Role::Assistant, Vec::new())),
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
    let req = request(vec![Arc::new(Message::new(
        Role::Assistant,
        vec![Block::RedactedThinking(RedactedThinking { data: "opaque".into(), api: None })],
    ))]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(
        v["messages"][0]["content"][0],
        json!({"type": "redacted_thinking", "data": "opaque"})
    );
}

#[test]
fn non_text_system_block_is_unsupported() {
    let req = request(vec![Arc::new(Message::new(
        Role::System,
        vec![Block::Image(Image::new(Source::Inline {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        }))],
    ))]);
    assert_unsupported(req, "`image` block in a system message");
}

#[test]
fn unknown_block_is_unsupported() {
    let req = request(vec![Arc::new(Message::new(Role::User, vec![custom()]))]);
    assert_unsupported(req, "`test.custom` block in a user message");
}

#[test]
fn non_media_tool_result_block_is_unsupported() {
    let nested = ToolUse { id: "x".into(), name: "y".into(), input: json!({}) };
    let req = request(vec![tool_result("c1", vec![Block::ToolUse(nested)])]);
    assert_unsupported(req, "`tool_use` block in a tool result");
}

#[tokio::test]
async fn unsupported_request_errors_without_sending() {
    use harness_core::Provider;

    // Nothing listens on port 1: a request that reached the network would fail with `Transport`.
    let p = provider_at("http://127.0.0.1:1");
    let req = request(vec![Arc::new(Message::new(Role::User, vec![custom()]))]);
    let err = stream_error(p.complete(req)).await;
    assert_eq!(err.kind, ProviderErrorKind::Unsupported);
}

/// The error for a response with `status` and `body`, before its headers are read.
fn http_error(status: u16, body: &str) -> harness_core::ProviderError {
    crate::classify(harness_core::ProviderError::http(status, body), body)
}

#[test]
fn http_errors_are_classified_by_status() {
    for (status, kind, retryable) in [
        (429, ProviderErrorKind::RateLimited, true),
        (529, ProviderErrorKind::Overloaded, true),
        (401, ProviderErrorKind::Auth, false),
        (403, ProviderErrorKind::Auth, false),
        (400, ProviderErrorKind::InvalidRequest, false),
        (404, ProviderErrorKind::InvalidRequest, false),
        (413, ProviderErrorKind::ContextOverflow, false),
        (422, ProviderErrorKind::InvalidRequest, false),
        (500, ProviderErrorKind::Server, true),
        (503, ProviderErrorKind::Server, true),
    ] {
        let body = r#"{"type":"error","error":{"type":"x","message":"m"}}"#;
        let err = http_error(status, body);
        assert_eq!((err.kind, err.is_retryable(), err.status), (kind, retryable, Some(status)));
        assert_eq!((&*err.message, err.detail()), (&*format!("http {status}"), Some(body)));
        assert_eq!(err.code(), Some("x"));
    }
}

#[test]
fn overloaded_error_body_is_overloaded_whatever_the_status() {
    let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    let err = http_error(500, body);
    assert_eq!(err.kind, ProviderErrorKind::Overloaded);
    assert!(err.is_retryable());
}

#[tokio::test]
async fn a_request_that_holds_too_much_is_a_context_overflow() {
    let error = |kind: &str, message: &str| {
        json!({"type": "error", "error": {"type": kind, "message": message}}).to_string()
    };
    let invalid = "invalid_request_error";
    let too_much = [
        "prompt is too long: 214513 tokens > 200000 maximum",
        "too many total text bytes: 34000002 > 32000000",
        "too many images and documents: 600 + 1 > 600",
        "A maximum of 600 PDF pages may be provided.",
        "Total number of pages in PDFs exceed max allowed page count: 600",
    ];
    let too_much = too_much.map(|m| (error(invalid, m), ProviderErrorKind::ContextOverflow));
    for (body, kind) in too_much.into_iter().chain([
        (error("request_too_large", "m"), ProviderErrorKind::ContextOverflow),
        (error(invalid, "messages: required"), ProviderErrorKind::InvalidRequest),
    ]) {
        assert_eq!(http_error(400, &body).kind, kind, "{body}");
        assert_eq!(stream_error(assemble(vec![sse(&body)])).await.kind, kind, "{body}");
    }
}

const MESSAGE_START: &str = r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"claude-test","usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":7,"cache_creation_input_tokens":3}}}"#;

async fn stream_error(
    s: impl futures::Stream<Item = ProviderEvent>,
) -> harness_core::ProviderError {
    let mut s = std::pin::pin!(s);
    while let Some(ev) = s.next().await {
        match ev {
            ProviderEvent::Error(e) => return e,
            ProviderEvent::Done { .. } => panic!("expected an error, got Done"),
            ProviderEvent::Delta(_) | ProviderEvent::Usage(_) => {}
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
            ProviderEvent::Delta(_) | ProviderEvent::Usage(_) => {}
        }
    }
    panic!("stream ended without Done");
}

fn stop_events(stop_reason: &str) -> Vec<String> {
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
        ("model_context_window_exceeded", StopReason::ContextOverflow),
        ("pause_turn", StopReason::Pause),
        ("interrupted", StopReason::Other("interrupted".into())),
    ] {
        let (_, stop, _) = done(assemble(stop_events(wire))).await;
        assert_eq!(stop, expected, "{wire}");
    }
}

#[tokio::test]
async fn assembler_errors_when_stream_ends_without_stop_reason() {
    let events = vec![sse(MESSAGE_START), sse(r#"{"type":"message_stop"}"#)];
    let err = stream_error(assemble(events)).await;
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
    let (_, _, usage) = done(assemble(events)).await;
    assert_eq!(
        usage,
        harness_core::Usage {
            input_tokens: 10,
            output_tokens: 42,
            cache_read_input_tokens: 9,
            cache_creation_input_tokens: 3,
            cache_creation_1h_input_tokens: 0,
        }
    );
}

#[tokio::test]
async fn a_reply_that_breaks_off_says_what_it_had_used() {
    let start = MESSAGE_START.replace(
        r#""cache_creation_input_tokens":3"#,
        r#""cache_creation_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":1,"ephemeral_1h_input_tokens":2}"#,
    );
    let events = vec![
        sse(&start),
        sse(r#"{"type":"ping"}"#),
        sse(r#"{"type":"message_delta","delta":{},"usage":{"output_tokens":42}}"#),
        sse(r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#),
    ];
    let events: Vec<_> = assemble(events).collect().await;
    let used = |output_tokens| harness_core::Usage {
        input_tokens: 10,
        output_tokens,
        cache_read_input_tokens: 7,
        cache_creation_input_tokens: 3,
        cache_creation_1h_input_tokens: 2,
    };
    let [ProviderEvent::Usage(first), ProviderEvent::Usage(last), ProviderEvent::Error(_)] =
        events[..]
    else {
        panic!("{events:?}");
    };
    assert_eq!([first, last], [used(1), used(42)]);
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
    let (content, _, _) = done(assemble(events)).await;
    let block = content[0].as_redacted_thinking().expect("redacted_thinking");
    assert_eq!(block.data, "opaque");
}

#[tokio::test]
async fn assembler_keeps_start_input_when_no_json_deltas_follow() {
    let mut events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"now","input":{}}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":0}"#),
    ];
    events.extend(stop_events("tool_use").into_iter().skip(1));
    let (content, _, _) = done(assemble(events)).await;
    let tu = content[0].as_tool_use().expect("tool_use");
    assert_eq!(tu.input, json!({}));
}

#[tokio::test]
async fn assembler_keeps_unknown_blocks_and_sends_them_back_verbatim() {
    let mut events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"s","name":"web_search","input":{}}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":"}}"#,
        ),
        sse(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"rust\"}"}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":0}"#),
        sse(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"s","content":[{"type":"web_search_result","url":"https://example.com"}]}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":1}"#),
        sse(
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":"found"}}"#,
        ),
        sse(r#"{"type":"content_block_stop","index":2}"#),
    ];
    events.extend(stop_events("end_turn").into_iter().skip(1));
    let received: Vec<_> = assemble(events).collect().await;
    assert!(tool_input_deltas(&received).is_empty(), "{received:?}");
    let (content, _, _) = done(stream::iter(received)).await;
    assert_eq!(content.len(), 3);
    let server_use = content[0].as_custom().expect("custom block");
    assert_eq!(server_use.tag(), "server_tool_use");
    assert_eq!(server_use.data()["input"], json!({"query": "rust"}));

    let req = request(vec![Arc::new(Message::new(Role::Assistant, content))]);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(
        v["messages"][0]["content"],
        json!([
            {"type": "server_tool_use", "id": "s", "name": "web_search", "input": {"query": "rust"}},
            {
                "type": "web_search_tool_result",
                "tool_use_id": "s",
                "content": [{"type": "web_search_result", "url": "https://example.com"}],
            },
            {"type": "text", "text": "found"},
        ])
    );
}

#[tokio::test]
async fn assembler_errors_on_a_malformed_known_block() {
    let events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t"}}"#,
        ),
    ];
    let err = stream_error(assemble(events)).await;
    assert_eq!(err.kind, ProviderErrorKind::Stream);
    assert!(err.message.contains("malformed tool_use block"), "{err}");
}

#[tokio::test]
async fn assembler_rejects_input_only_blocks_in_output() {
    let events = vec![
        sse(MESSAGE_START),
        sse(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}}"#,
        ),
    ];
    let err = stream_error(assemble(events)).await;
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
    let received: Vec<_> = assemble(events).collect().await;
    let [ProviderEvent::Usage(_), ProviderEvent::Error(error)] = &received[..] else {
        panic!("{received:?}");
    };
    assert_eq!(error.kind, ProviderErrorKind::Stream);
}

#[tokio::test]
async fn assembler_errors_on_delta_for_unstarted_block() {
    let events = vec![
        sse(MESSAGE_START),
        sse(r#"{"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"x"}}"#),
    ];
    let err = stream_error(assemble(events)).await;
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
    assert!(err.is_retryable());
    assert!(err.detail().unwrap().contains("busy"), "{err}");
    assert!(!format!("{err}{err:?}").contains("busy"), "the body is in the text of {err}");
    assert!(!err.detail().unwrap().contains(secret), "the request is in the detail of {err}");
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
async fn betas_and_what_they_allow_are_sent() {
    let builder = Anthropic::builder().api_key("test").model("claude-test").max_tokens(1);
    let (url, server) = harness_testing::serve_once("400 Bad Request", "{}").await;
    let p = builder.base_url(url).beta("thinking-binding-controls-2026-08-01").beta("b").build();
    let head = request_head(p.unwrap(), server).await;
    assert!(head.contains("anthropic-beta: thinking-binding-controls-2026-08-01,b\r\n"), "{head}");
    let (url, server) = harness_testing::serve_once("400 Bad Request", "{}").await;
    let head = request_head(provider_at(&url), server).await;
    assert!(!head.contains("anthropic-beta"), "{head}");

    let thinking =
        json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}});
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params.extra.insert("thinking".into(), thinking.clone());
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["thinking"], thinking);
}

/// Its signature holds the reasoning; without it the thinking after it is refused.
#[tokio::test]
async fn a_thinking_block_that_got_no_text_is_kept() {
    let events = reply_events(
        &[
            (
                json!({"type": "thinking", "thinking": "", "signature": ""}),
                &[json!({"type": "signature_delta", "signature": "sig"})],
                true,
            ),
            (json!({"type": "text", "text": "a"}), &[], true),
        ],
        "end_turn",
    );
    let (content, _, _) = done(assemble(events)).await;
    let messages = messages_sent(vec![Arc::new(Message::user("q")), assistant(content)]);
    let kept = json!({"type": "thinking", "thinking": "", "signature": "sig"});
    assert_eq!(messages[1]["content"][0], kept);
}

#[tokio::test]
async fn auth_token_requests_send_anthropic_version() {
    let (url, server) = harness_testing::serve_once("400 Bad Request", "{}").await;
    let p = Anthropic::builder()
        .auth_token("tok")
        .model("claude-test")
        .max_tokens(4096)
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
        sse(r#"{"type":"content_block_stop","index":0}"#),
        sse(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#),
        sse(r#"{"type":"message_stop"}"#),
    ];
    let (content, _, _) = done(assemble(events)).await;
    assert_eq!(content[0].as_text().expect("text").text, "hi");
}

#[tokio::test]
async fn output_a_block_cannot_hold_is_unsupported() {
    let start = |block| json!({"type": "content_block_start", "index": 0, "content_block": block});
    let delta = |delta| json!({"type": "content_block_delta", "index": 0, "delta": delta});
    let citation = json!({"type": "char_location", "cited_text": "x"});
    let text = json!({"type": "text", "text": "", "citations": null});
    for (events, needle) in [
        (
            vec![
                start(text.clone()),
                delta(json!({"type": "citations_delta", "citation": citation})),
            ],
            "cites sources",
        ),
        (
            vec![start(json!({"type": "text", "text": "", "citations": [citation]}))],
            "cites sources",
        ),
        (vec![start(text), delta(json!({"type": "future_delta", "x": 1}))], "`future_delta`"),
    ] {
        let events = events.iter().map(|e| e.to_string());
        let events = [sse(MESSAGE_START)].into_iter().chain(events).chain(stop_events("end_turn"));
        let err = stream_error(assemble(events.collect())).await;
        assert_eq!(err.kind, ProviderErrorKind::Unsupported);
        assert!(err.message.contains(needle), "{err}");
    }
}

/// A reply of `blocks` with `stop_reason`; each block is its start, its deltas, and whether it is
/// stopped.
fn reply_events(
    blocks: &[(serde_json::Value, &[serde_json::Value], bool)],
    stop_reason: &str,
) -> Vec<String> {
    let mut events = vec![sse(MESSAGE_START)];
    for (index, (block, deltas, stopped)) in blocks.iter().enumerate() {
        let start = json!({"type": "content_block_start", "index": index, "content_block": block});
        events.push(start.to_string());
        events.extend(deltas.iter().map(|delta| {
            json!({"type": "content_block_delta", "index": index, "delta": delta}).to_string()
        }));
        if *stopped {
            events.push(json!({"type": "content_block_stop", "index": index}).to_string());
        }
    }
    events.extend(stop_events(stop_reason).into_iter().skip(1));
    events
}

#[tokio::test]
async fn a_reply_cut_short_keeps_no_tool_uses_and_no_open_block_but_text() {
    let tool = |id: &str| json!({"type": "tool_use", "id": id, "name": "write", "input": {}});
    let whole = [json!({"type": "input_json_delta", "partial_json": "{\"path\":\"a\"}"})];
    let part = [json!({"type": "input_json_delta", "partial_json": "{\"path\":\"a"})];
    let text = json!({"type": "text", "text": "I will"});
    let thinking = json!({"type": "thinking", "thinking": "hm"});
    for (stop_reason, stop) in [
        ("max_tokens", harness_core::StopReason::MaxTokens),
        ("stop_sequence", harness_core::StopReason::StopSequence),
        ("refusal", harness_core::StopReason::Refusal),
        ("model_context_window_exceeded", harness_core::StopReason::ContextOverflow),
        (
            "schema_enforcement_failed",
            harness_core::StopReason::Other("schema_enforcement_failed".into()),
        ),
    ] {
        for last in [
            (tool("b"), &[][..], true),
            (tool("b"), &[][..], false),
            (tool("b"), &part[..], true),
            (tool("b"), &whole[..], true),
            (thinking.clone(), &[][..], false),
        ] {
            let blocks = [(text.clone(), &[][..], true), (tool("a"), &whole[..], true), last];
            let (content, got, usage) = done(assemble(reply_events(&blocks, stop_reason))).await;
            assert_eq!(got, stop);
            assert_eq!(usage.input_tokens, 10);
            assert_eq!(harness_core::render_text(&content), "I will");
            assert_eq!(content.len(), 1, "{content:?}");
        }
        let (content, _, _) =
            done(assemble(reply_events(&[(text.clone(), &[], false)], stop_reason))).await;
        assert_eq!(harness_core::render_text(&content), "I will");
    }
}

#[tokio::test]
async fn a_finished_reply_with_a_block_left_open_is_an_error() {
    let tool = json!({"type": "tool_use", "id": "a", "name": "write", "input": {}});
    for block in [tool, json!({"type": "text", "text": "hi"})] {
        let open = reply_events(&[(block.clone(), &[], false)], "tool_use");
        let incomplete: Vec<String> = reply_events(&[(block, &[], true)], "tool_use")
            .iter()
            .map(|e| e.replace("content_block_stop\"", "content_block_stop\",\"incomplete\":true"))
            .collect();
        for events in [open, incomplete] {
            assert_eq!(stream_error(assemble(events)).await.kind, ProviderErrorKind::Stream);
        }
    }
}

#[tokio::test]
async fn events_that_break_the_documented_order_are_errors() {
    let start = |index: u64| {
        json!({"type": "content_block_start", "index": index,
               "content_block": {"type": "tool_use", "id": format!("t{index}"), "name": "x",
                                 "input": {}}})
        .to_string()
    };
    let text = json!({"type": "content_block_start", "index": 0,
                      "content_block": {"type": "text", "text": "second"}})
    .to_string();
    let delta = json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "input_json_delta", "partial_json": "{}"}})
    .to_string();
    let stop = json!({"type": "content_block_stop", "index": 0}).to_string();
    let first = sse(MESSAGE_START);
    let foreign = json!({"type": "message_start", "message": {"role": "user"}}).to_string();
    let filled = json!({"type": "message_start", "message": {"content": [{"type": "text"}]}});
    for (events, needle) in [
        (vec![start(0)], "does not begin with message_start"),
        (vec![first.clone(), first.clone()], "second message_start"),
        (vec![foreign], "role `user`"),
        (vec![filled.to_string()], "already holds content"),
        (vec![first.clone(), start(u64::MAX)], "the next block is 0"),
        (vec![first.clone(), start(1_000_000_000_000_000_000)], "the next block is 0"),
        (vec![first.clone(), start(1)], "the next block is 0"),
        (vec![first.clone(), start(0), text], "the next block is 1"),
        (vec![first.clone(), start(0), stop.clone(), delta], "stopped block 0"),
        (vec![first.clone(), start(0), stop.clone(), stop.clone()], "stopped block 0"),
        (vec![first.clone(), stop], "unstarted block 0"),
        (
            vec![first, start(0), start(0).replace("\"index\":0", "\"index\":1")],
            "two tool uses have the id `t0`",
        ),
    ] {
        let err = stream_error(assemble(events)).await;
        assert!(err.message.contains(needle), "{err} must mention {needle}");
        assert!(!err.is_retryable());
    }
}

#[tokio::test]
async fn a_response_that_ends_before_message_stop_is_a_retryable_error() {
    let mut events = stop_events("end_turn");
    events.pop();
    let err = stream_error(assemble(events)).await;
    assert_eq!((err.kind, err.is_retryable()), (ProviderErrorKind::Transport, true));
}

fn tool_use_events(start: serde_json::Value, partial_json: &str) -> Vec<String> {
    let start = json!({"type": "content_block_start", "index": 0, "content_block": start});
    let delta = json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "input_json_delta", "partial_json": partial_json}});
    let stop = json!({"type": "content_block_stop", "index": 0});
    let mut events = [MESSAGE_START, &start.to_string(), &delta.to_string(), &stop.to_string()]
        .map(sse)
        .to_vec();
    events.extend(stop_events("tool_use").into_iter().skip(1));
    events
}

#[tokio::test]
async fn tool_input_deltas_skip_keepalives_and_empty_fragments() {
    let start = json!({"type":"tool_use","id":"t","name":"echo","input":{}});
    let mut events = tool_use_events(start, "{}");
    events.insert(2, sse(r#"{"type":"ping"}"#));
    events.insert(3, sse(r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}"#));
    let received: Vec<_> = assemble(events).collect().await;
    assert_eq!(tool_input_deltas(&received), [("t".into(), "echo".into(), "{}".into())]);
    assert!(matches!(received.last(), Some(ProviderEvent::Done { .. })));
}

#[tokio::test]
async fn finished_input_that_is_not_an_object_is_kept_as_its_text() {
    for raw in [r#"{"text": "unterminated"#, "[1, 2]", " "] {
        let start = json!({"type": "tool_use", "id": "t", "name": "echo", "input": {}});
        let (content, stop, _) = done(assemble(tool_use_events(start, raw))).await;
        let tu = content[0].as_tool_use().expect("tool_use");
        assert_eq!((&*tu.id, &*tu.name, &tu.input), ("t", "echo", &json!(raw)));
        assert_eq!(stop, harness_core::StopReason::ToolUse);

        let req = request(vec![Arc::new(Message::new(Role::Assistant, content))]);
        let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
        assert_eq!(v["messages"][0]["content"][0]["input"], json!({"raw_arguments": raw}));
    }
}

#[tokio::test]
async fn a_server_tools_input_that_is_not_an_object_is_a_retryable_error() {
    let start = json!({"type": "server_tool_use", "id": "s", "name": "web_search", "input": {}});
    let err = stream_error(assemble(tool_use_events(start, "{\"query\""))).await;
    assert!(err.is_retryable(), "{err}");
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

#[tokio::test]
async fn assembler_errors_on_a_tool_use_without_an_id() {
    for start in [
        json!({"type": "tool_use", "name": "echo", "input": {}}),
        json!({"type": "tool_use", "id": "", "name": "echo", "input": {}}),
        json!({"type": "tool_use", "id": "t", "name": "", "input": {}}),
    ] {
        let err = stream_error(assemble(tool_use_events(start.clone(), "{}"))).await;
        assert_eq!(err.kind, ProviderErrorKind::Stream, "{start}");
    }
}

#[test]
fn stop_and_extra_params_are_sent() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params.stop_sequences = vec!["END".into()];
    req.params.extra.insert("top_k".into(), json!(5));
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["stop_sequences"], json!(["END"]));
    assert_eq!(v["top_k"], 5);
}

#[test]
fn disable_thinking_is_sent_as_thinking_disabled() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    req.params = ModelParams::new().disable_thinking().extra("top_k", json!(5));
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["thinking"], json!({"type": "disabled"}));
    assert_eq!(v["top_k"], 5);

    req.params =
        ModelParams::new().disable_thinking().extra("thinking", json!({"type": "enabled"}));
    assert_unsupported(req, "`thinking`");
}

fn assistant(blocks: Vec<harness_core::Block>) -> Arc<Message> {
    Arc::new(Message::new(Role::Assistant, blocks))
}

fn call(id: &str) -> harness_core::Block {
    Block::ToolUse(ToolUse { id: id.into(), name: "now".into(), input: json!({}) })
}

fn signed_thinking() -> harness_core::Block {
    Block::Thinking(Thinking {
        text: "hmm".into(),
        signature: Some("sig".into()),
        ..Default::default()
    })
}

fn ok() -> harness_core::Content {
    vec![Block::text("ok")]
}

/// The `thinking` field `messages` are sent with under `thinking`.
fn thinking_sent(thinking: serde_json::Value, messages: Vec<Arc<Message>>) -> serde_json::Value {
    let mut req = request(messages);
    req.params = ModelParams::new().extra("thinking", thinking);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    v.get("thinking").cloned().unwrap_or_default()
}

#[test]
fn manual_thinking_is_dropped_for_a_tool_loop_that_began_without_it() {
    let manual = json!({"type": "enabled", "budget_tokens": 1024});
    let q = || Arc::new(Message::user("q"));

    // A loop begun on another provider, its unsigned thinking dropped by `LowerBlocks`.
    let begun_elsewhere = vec![q(), assistant(vec![call("a")]), tool_result("a", ok())];
    let mut req = request(begun_elsewhere.clone());
    req.params = ModelParams::new().extra("thinking", manual.clone());
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["messages"][1]["content"][0]["type"], "tool_use");
    assert!(v.get("thinking").is_none(), "{v}");

    let note_after_results = [begun_elsewhere.clone(), vec![q()]].concat();
    assert_eq!(thinking_sent(manual.clone(), note_after_results), json!(null));
    let answered = Arc::new(Message::assistant("done"));
    let new_turn = [begun_elsewhere.clone(), vec![answered, q()]].concat();
    assert_eq!(thinking_sent(manual.clone(), new_turn), manual, "a new turn needs no thinking");
    let adaptive = json!({"type": "adaptive"});
    assert_eq!(thinking_sent(adaptive.clone(), begun_elsewhere), adaptive);

    let interleaved = vec![
        q(),
        assistant(vec![signed_thinking(), call("a")]),
        tool_result("a", ok()),
        assistant(vec![call("b")]),
        tool_result("b", ok()),
    ];
    assert_eq!(thinking_sent(manual.clone(), interleaved), manual);
    let redacted: harness_core::Block =
        Block::RedactedThinking(RedactedThinking { data: "x".into(), api: None });
    let redacted = vec![q(), assistant(vec![redacted, call("a")]), tool_result("a", ok())];
    assert_eq!(thinking_sent(manual.clone(), redacted), manual);
    let after_an_earlier_turn = vec![
        q(),
        assistant(vec![call("a")]),
        tool_result("a", ok()),
        Arc::new(Message::assistant("done")),
        q(),
        assistant(vec![signed_thinking(), call("b")]),
        tool_result("b", ok()),
    ];
    assert_eq!(thinking_sent(manual.clone(), after_an_earlier_turn), manual);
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
    req.tools.push(ToolSpec { name: "t".into(), description: "d".into(), input_schema: json!({}) });
    req.params = ModelParams {
        temperature: Some(0.5),
        tool_choice: ToolChoice::Required,
        stop_sequences: vec!["x".into()],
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
fn build_requires_a_credential_a_model_and_an_output_limit() {
    use crate::BuildError;
    let err = Anthropic::builder().model("m").max_tokens(1).build().unwrap_err();
    assert!(matches!(err, BuildError::MissingCredential), "{err}");
    let err = Anthropic::builder().api_key("k").max_tokens(1).build().unwrap_err();
    assert!(matches!(err, BuildError::MissingModel), "{err}");
    let err = Anthropic::builder().api_key("k").model("m").build().unwrap_err();
    assert!(matches!(err, BuildError::MissingMaxTokens), "{err}");
    assert!(Anthropic::builder().auth_token("t").model("m").max_tokens(1).build().is_ok());
}

#[test]
fn debug_output_redacts_the_credential() {
    let p = Anthropic::builder().api_key("sk-secret").model("m").max_tokens(1).build().unwrap();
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
        .model("m")
        .max_tokens(1)
        .build()
        .unwrap();
    assert!(matches!(&p.credential, crate::Credential::ApiKey(k) if k == "k"));
    assert_eq!(p.base_url, "http://x");

    let p = from_vars(&[("ANTHROPIC_AUTH_TOKEN", "t"), ("ANTHROPIC_API_KEY", "")])
        .unwrap()
        .model("m")
        .max_tokens(1)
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
    let err = from_vars(&[]).unwrap().model("m").max_tokens(1).build().unwrap_err();
    assert!(matches!(err, crate::BuildError::MissingCredential), "{err}");
}

#[test]
fn blank_text_is_omitted() {
    for blank in ["", " ", "\n\n\t", "\u{a0}"] {
        let empty = || Block::text(blank);
        let req = request(vec![
            Arc::new(Message::system(blank)),
            Arc::new(Message::user(blank)),
            Arc::new(Message::user("q")),
            assistant(vec![empty()]),
            assistant(vec![empty(), call("a")]),
            tool_result("a", vec![empty()]),
        ]);
        let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
        assert!(v.get("system").is_none(), "{v}");
        assert_eq!(
            v["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "q"}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "a", "name": "now", "input": {}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "a", "is_error": false, "content": []},
                ]},
            ])
        );
    }
}

fn messages_sent(messages: Vec<Arc<Message>>) -> Vec<serde_json::Value> {
    let v = serde_json::to_value(provider().build_wire(&request(messages)).unwrap()).unwrap();
    v["messages"].as_array().unwrap().clone()
}

/// The API answers a blank text block in a request with a 400: "text content blocks must contain
/// non-whitespace text".
#[tokio::test]
async fn a_blank_text_block_the_model_wrote_is_not_sent_back() {
    let events = reply_events(
        &[
            (
                json!({"type": "text", "text": ""}),
                &[json!({"type": "text_delta", "text": "\n\n"})],
                true,
            ),
            (json!({"type": "tool_use", "id": "t1", "name": "echo", "input": {}}), &[], true),
        ],
        "tool_use",
    );
    let (content, _, _) = done(assemble(events)).await;
    let messages = messages_sent(vec![
        Arc::new(Message::user("q")),
        assistant(content),
        tool_result("t1", ok()),
    ]);
    let blank = messages
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .filter(|b| b["type"] == "text" && b["text"].as_str().unwrap().trim().is_empty())
        .count();
    assert_eq!(blank, 0, "{messages:#?}");
}

fn failed_result(content: harness_core::Content) -> Arc<Message> {
    let failed = ToolResult { id: "a".into(), content, is_error: true, error_kind: None };
    Arc::new(Message::tool_results(vec![failed]))
}

/// The API answers `is_error: true` with no content with a 400: "content cannot be empty if
/// `is_error` is true".
#[test]
fn a_failed_tool_result_without_text_is_sent_with_content() {
    for content in [vec![], vec![Block::text("")], vec![Block::text(" \n")]] {
        let history =
            vec![Arc::new(Message::user("q")), assistant(vec![call("a")]), failed_result(content)];
        let messages = messages_sent(history);
        let result = &messages[2]["content"][0];
        assert_eq!(result["is_error"], true);
        let text = "The tool failed without a message.";
        assert_eq!(result["content"], json!([{"type": "text", "text": text}]), "{result}");
    }
}

/// The API answers one with a 400: "all content must be type `text` if `is_error` is true".
#[test]
fn a_failed_tool_result_with_an_image_is_unsupported() {
    let image = Block::Image(Image::new(Source::Inline {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    }));
    let content = vec![Block::text("boom"), image];
    assert_unsupported(request(vec![failed_result(content.clone())]), "LowerBlocks");
    assert_eq!(messages_sent(vec![tool_result("a", content)]).len(), 1);
}

/// The API answers an empty user message with a 400: "user messages must have non-empty content".
#[test]
fn an_empty_user_message_is_not_sent_without_content() {
    let user = |text: &str| Arc::new(Message::user(text));
    let messages = messages_sent(vec![user(""), user("hello")]);
    assert!(messages.iter().all(|m| !m["content"].as_array().unwrap().is_empty()), "{messages:?}");
    assert_eq!(messages.len(), 1);
}

#[test]
fn a_request_that_ends_without_its_blank_user_message_is_unsupported() {
    let user = |text: &str| Arc::new(Message::user(text));
    let answer = || assistant(vec![Block::text("answer")]);
    let blank_reply = || assistant(vec![Block::text("\n")]);
    for messages in [
        vec![user("")],
        vec![user(" "), blank_reply()],
        vec![user("q"), answer(), user("\n")],
        vec![user("q"), answer(), user("\n"), blank_reply()],
    ] {
        assert_unsupported(request(messages), "user message");
    }
    for (messages, kept) in [
        (vec![user("q"), user("")], 1),
        (vec![user(""), user("q"), answer()], 2),
        (vec![user("q"), answer(), blank_reply()], 2),
    ] {
        assert_eq!(messages_sent(messages).len(), kept);
    }
}

#[test]
fn a_block_in_a_message_its_role_cannot_send_is_unsupported() {
    let result = || {
        Block::ToolResult(ToolResult {
            id: "a".into(),
            content: ok(),
            is_error: false,
            error_kind: None,
        })
    };
    let text = || Block::text("loose");
    for (role, block, needle) in [
        (Role::Tool, text(), "`text` block in a tool message"),
        (Role::User, result(), "`tool_result` block in a user message"),
        (Role::User, call("a"), "`tool_use` block in a user message"),
        (Role::User, signed_thinking(), "`thinking` block in a user message"),
        (Role::Assistant, result(), "`tool_result` block in a assistant message"),
    ] {
        assert_unsupported(request(vec![Arc::new(Message::new(role, vec![block]))]), needle);
    }
}

#[test]
fn a_temperature_json_cannot_hold_is_unsupported() {
    for t in [f32::NAN, f32::INFINITY] {
        let mut req = request(vec![Arc::new(Message::user("hi"))]);
        req.params = ModelParams::new().temperature(t);
        assert_unsupported(req, "temperature");
    }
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
fn media_the_api_cannot_read_is_unsupported() {
    let sheet = Source::inline("text/csv", b"a,b");
    let not_text = Source::inline("text/plain", b"\xff");
    for (block, needle) in [
        (Image::new(Source::file("other", "file_1")).into(), "`image` block in a file of `other`"),
        (Document::new(Source::file("other", "f")).into(), "block in a file of `other`"),
        (Document::new(sheet).into(), "`attached_document` block of type `text/csv`"),
        (Document::new(not_text).into(), "is not UTF-8"),
    ] {
        let block: Block = block;
        for message in [
            Arc::new(Message::new(Role::User, vec![block.clone()])),
            tool_result("c1", vec![block]),
        ] {
            assert_unsupported(request(vec![message]), needle);
        }
    }
}

#[test]
fn reasoning_of_another_api_is_left_out() {
    let thought = |api: Option<&str>| {
        let (text, api) = ("hm".into(), api.map(Into::into));
        Block::Thinking(Thinking { text, api, signature: Some("sig".into()), ..Default::default() })
    };
    let redacted = RedactedThinking { data: "x".into(), api: Some("other".into()) };
    let foreign = vec![thought(Some("other")), Block::RedactedThinking(redacted)];
    let mut spoke = foreign.clone();
    spoke.extend([thought(Some("anthropic")), Block::text("a")]);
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
    assert_eq!(
        own["content"],
        json!([
            {"type": "thinking", "thinking": "hm", "signature": "sig"},
            {"type": "text", "text": "a"},
        ])
    );
}

#[test]
fn effort_is_sent_in_the_output_config() {
    let mut req = request(vec![Arc::new(Message::user("hi"))]);
    let format = json!({"type": "json_schema"});
    req.params =
        ModelParams::new().effort(Effort::XHigh).extra("output_config", json!({"format": format}));
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["output_config"], json!({"format": format, "effort": "xhigh"}));

    req.params = ModelParams::new().effort(Effort::Low);
    let v = serde_json::to_value(provider().build_wire(&req).unwrap()).unwrap();
    assert_eq!(v["output_config"], json!({"effort": "low"}));

    for (params, needle) in [
        (ModelParams::new().effort(Effort::Minimal), "`minimal`"),
        (
            ModelParams::new().effort(Effort::Low).extra("output_config", json!({"effort": "low"})),
            "both set `effort`",
        ),
        (ModelParams::new().effort(Effort::Low).extra("output_config", json!(1)), "not an object"),
    ] {
        req.params = params;
        assert_unsupported(req.clone(), needle);
    }
}

#[tokio::test]
async fn media_the_api_does_not_take_is_told_from_media_it_could_not_fetch() {
    let failed = |code: &str| json!({"error_code": code});
    let locked = "messages.0.content.0.document.source.base64.data: The PDF specified is password \
                  protected.";
    let long = "messages.0.content.0.pdf.source.base64.data: A maximum of 600 PDF pages may be \
                provided.";
    let heavy = "messages.0.content.0.image.source.base64: image exceeds 10 MB maximum: 15419132 \
                 bytes > 10485760 bytes";
    for (message, details, kind) in [
        (
            "Could not process PDF",
            failed("media_processing_failed"),
            ProviderErrorKind::UnreadableMedia,
        ),
        (locked, json!(null), ProviderErrorKind::UnreadableMedia),
        (long, json!(null), ProviderErrorKind::UnreadableMedia),
        (heavy, json!(null), ProviderErrorKind::UnreadableMedia),
        ("m", failed("image_dimensions_too_large"), ProviderErrorKind::UnreadableMedia),
        ("Unable to download", failed("media_download_failed"), ProviderErrorKind::InvalidRequest),
    ] {
        let error =
            json!({"type": "invalid_request_error", "message": message, "details": details});
        let body = json!({"type": "error", "error": error}).to_string();
        for error in [http_error(400, &body), stream_error(assemble(vec![sse(&body)])).await] {
            assert_eq!(error.kind, kind, "{body}");
            assert!(!error.is_retryable());
        }
    }
}
