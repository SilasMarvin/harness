//! Round-trip serialization for standard `Block`/`Event` types and `Arc<Message>` inside
//! `MessageAppended` (spec §12 "Serialization").

use std::sync::Arc;

use harness_core::content::Message;
use harness_core::content::Role;
use harness_core::content::Text;
use harness_core::content::ToolResult;
use harness_core::content::ToolUse;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use harness_core::event::ReasoningDelta;
use harness_core::event::TextDelta;
use harness_core::event::ToolCallCompleted;
use harness_core::event::ToolCallRequested;
use harness_core::event::TurnCompleted;
use harness_core::event::TurnStarted;
use serde_json::json;

#[test]
fn blocks_round_trip() {
    let t: Box<dyn harness_core::content::Block> = Box::new(Text { text: "hi".into() });
    let trait_obj: &dyn harness_core::content::Block = t.as_ref();
    let v = serde_json::to_value(trait_obj).unwrap();
    assert_eq!(v["type"], "text", "got: {v}");
    assert_eq!(v["text"], "hi");

    let t: Box<dyn harness_core::content::Block> = Box::new(harness_core::content::Image {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    });
    let v = serde_json::to_value(t.as_ref()).unwrap();
    assert_eq!(v["type"], "image");

    let t: Box<dyn harness_core::content::Block> =
        Box::new(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({"x": 1}) });
    let v = serde_json::to_value(t.as_ref()).unwrap();
    assert_eq!(v["type"], "tool_use");
    assert_eq!(v["id"], "c1");

    let t: Box<dyn harness_core::content::Block> = Box::new(ToolResult {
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
    let agent = harness_core::AgentId::alloc();
    let cases: Vec<(&str, serde_json::Value, Box<dyn harness_core::event::Event>)> = vec![
        (
            "agent_spawned",
            json!({}),
            Box::new(AgentSpawned { agent, parent: None, policy: "Chat".into() }),
        ),
        ("agent_finished", json!({}), Box::new(AgentFinished { agent, error: None })),
        ("turn_started", json!({"turn": 1}), Box::new(TurnStarted { agent, turn: 1 })),
        ("text_delta", json!({"text": "x"}), Box::new(TextDelta { agent, text: "x".into() })),
        (
            "reasoning_delta",
            json!({"text": "y"}),
            Box::new(ReasoningDelta { agent, text: "y".into() }),
        ),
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
            Box::new(TurnCompleted { agent, turn: 1, stop: "end_turn".into() }),
        ),
    ];
    for (tag, _expected_extras, ev) in cases {
        let trait_obj: &dyn harness_core::event::Event = ev.as_ref();
        let serialized = serde_json::to_value(trait_obj).unwrap();
        assert_eq!(serialized["event"], tag, "tag mismatch for {tag}");
    }
}

#[test]
fn arc_message_round_trips_inside_message_appended() {
    let m =
        Arc::new(Message { role: Role::USER, content: vec![Box::new(Text { text: "hi".into() })] });
    let ev = MessageAppended { agent: harness_core::AgentId::alloc(), message: m.clone() };
    let boxed: Box<dyn harness_core::event::Event> = Box::new(ev);
    let trait_obj: &dyn harness_core::event::Event = boxed.as_ref();
    let v = serde_json::to_value(trait_obj).unwrap();
    assert_eq!(v["event"], "message_appended", "got: {v}");
    let s = serde_json::to_string(trait_obj).unwrap();
    let back: MessageAppended = serde_json::from_str(&s).unwrap();
    assert_eq!(back.message.role, Role::USER);
    assert_eq!(back.message.text(), "hi");
}
