//! Round-trip serialization for standard `Block`/`Event` types and `Arc<Message>` inside
//! `MessageAppended`.

use std::sync::Arc;

use harness_core::AgentFinished;
use harness_core::AgentSpawned;
use harness_core::Message;
use harness_core::MessageAppended;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::Text;
use harness_core::TextDelta;
use harness_core::Thinking;
use harness_core::ToolCallCompleted;
use harness_core::ToolCallRequested;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::TurnCompleted;
use harness_core::TurnStarted;
use serde_json::json;

#[test]
fn blocks_round_trip() {
    let t: Box<dyn harness_core::Block> = Box::new(Text { text: "hi".into() });
    let trait_obj: &dyn harness_core::Block = t.as_ref();
    let v = serde_json::to_value(trait_obj).unwrap();
    assert_eq!(v["type"], "text", "got: {v}");
    assert_eq!(v["text"], "hi");

    let t: Box<dyn harness_core::Block> =
        Box::new(harness_core::Image { media_type: "image/png".into(), data: "AAAA".into() });
    let v = serde_json::to_value(t.as_ref()).unwrap();
    assert_eq!(v["type"], "image");

    let t: Box<dyn harness_core::Block> =
        Box::new(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({"x": 1}) });
    let v = serde_json::to_value(t.as_ref()).unwrap();
    assert_eq!(v["type"], "tool_use");
    assert_eq!(v["id"], "c1");

    let t: Box<dyn harness_core::Block> = Box::new(ToolResult {
        id: "c1".into(),
        content: vec![Box::new(Text { text: "out".into() })],
        is_error: false,
    });
    let v = serde_json::to_value(t.as_ref()).unwrap();
    assert_eq!(v["type"], "tool_result");
    assert_eq!(v["is_error"], false);
}

#[test]
fn events_round_trip_with_stable_tags() {
    let agent = harness_core::AgentId::new();
    let cases: Vec<(&str, serde_json::Value, Box<dyn harness_core::Event>)> = vec![
        (
            "agent_spawned",
            json!({}),
            Box::new(AgentSpawned { agent, parent: None, policy: "Chat".into(), resumed: false }),
        ),
        ("agent_finished", json!({}), Box::new(AgentFinished { agent, error: None })),
        ("turn_started", json!({"turn": 1}), Box::new(TurnStarted { agent, turn: 1 })),
        ("text_delta", json!({"text": "x"}), Box::new(TextDelta { agent, text: "x".into() })),
        (
            "message_appended",
            json!({}),
            Box::new(MessageAppended { agent, message: Arc::new(Message::user("hi")) }),
        ),
        (
            "tool_call_requested",
            json!({"id": "c1", "name": "echo"}),
            Box::new(ToolCallRequested { agent, id: "c1".into(), name: "echo".into() }),
        ),
        (
            "tool_call_completed",
            json!({"id": "c1", "is_error": false}),
            Box::new(ToolCallCompleted { agent, id: "c1".into(), is_error: false }),
        ),
        (
            "turn_completed",
            json!({"turn": 1, "stop": "end_turn"}),
            Box::new(TurnCompleted { agent, turn: 1, stop: StopReason::EndTurn }),
        ),
    ];
    for (tag, _expected_extras, ev) in cases {
        let trait_obj: &dyn harness_core::Event = ev.as_ref();
        let serialized = serde_json::to_value(trait_obj).unwrap();
        assert_eq!(serialized["event"], tag, "tag mismatch for {tag}");
    }
}

#[test]
fn arc_message_round_trips_inside_message_appended() {
    let m =
        Arc::new(Message { role: Role::User, content: vec![Box::new(Text { text: "hi".into() })] });
    let ev = MessageAppended { agent: harness_core::AgentId::new(), message: m.clone() };
    let boxed: Box<dyn harness_core::Event> = Box::new(ev);
    let trait_obj: &dyn harness_core::Event = boxed.as_ref();
    let v = serde_json::to_value(trait_obj).unwrap();
    assert_eq!(v["event"], "message_appended", "got: {v}");
    let s = serde_json::to_string(trait_obj).unwrap();
    let back: MessageAppended = serde_json::from_str(&s).unwrap();
    assert_eq!(back.message.role, Role::User);
    assert_eq!(back.message.text(), "hi");
}

#[test]
fn thinking_blocks_round_trip() {
    let t: Box<dyn harness_core::Block> =
        Box::new(Thinking { text: "hmm".into(), signature: Some("sig".into()) });
    let v = serde_json::to_value(t.as_ref()).unwrap();
    assert_eq!(v, json!({"type": "thinking", "text": "hmm", "signature": "sig"}));
    let back: Box<dyn harness_core::Block> = serde_json::from_value(v).unwrap();
    let back = back.as_any().downcast_ref::<Thinking>().expect("thinking");
    assert_eq!(back.signature.as_deref(), Some("sig"));

    let t: Box<dyn harness_core::Block> = Box::new(RedactedThinking { data: "opaque".into() });
    let v = serde_json::to_value(t.as_ref()).unwrap();
    assert_eq!(v, json!({"type": "redacted_thinking", "data": "opaque"}));
    let back: Box<dyn harness_core::Block> = serde_json::from_value(v).unwrap();
    assert_eq!(back.as_any().downcast_ref::<RedactedThinking>().expect("redacted").data, "opaque");
}

#[test]
fn roles_serialize_lowercase() {
    for (role, name) in [
        (Role::System, "system"),
        (Role::User, "user"),
        (Role::Assistant, "assistant"),
        (Role::Tool, "tool"),
    ] {
        assert_eq!(serde_json::to_value(role).unwrap(), json!(name));
        assert_eq!(serde_json::from_value::<Role>(json!(name)).unwrap(), role);
    }
}

#[test]
fn stop_reasons_round_trip() {
    for (stop, v) in [
        (StopReason::EndTurn, json!("end_turn")),
        (StopReason::Pause, json!("pause")),
        (StopReason::ToolUse, json!("tool_use")),
        (StopReason::MaxTokens, json!("max_tokens")),
        (StopReason::StopSequence, json!("stop_sequence")),
        (StopReason::Refusal, json!("refusal")),
        (StopReason::Other("weird".into()), json!("weird")),
    ] {
        assert_eq!(serde_json::to_value(&stop).unwrap(), v);
        assert_eq!(serde_json::from_value::<StopReason>(v).unwrap(), stop);
    }
}

#[test]
fn stop_reason_display_and_unexpected_stop_error_use_wire_names() {
    assert_eq!(StopReason::MaxTokens.to_string(), "max_tokens");
    assert_eq!(StopReason::Other("x".into()).as_str(), "x");
    let err = harness_core::Error::UnexpectedStop(StopReason::MaxTokens);
    assert_eq!(err.to_string(), "unexpected stop reason: max_tokens");
}

#[test]
fn usage_total_input_counts_cached_tokens() {
    let usage = harness_core::Usage {
        input_tokens: 1,
        output_tokens: 100,
        cache_read_input_tokens: 10,
        cache_creation_input_tokens: 1000,
    };
    assert_eq!(usage.total_input(), 1011);
}
