//! The JSON of messages and events is a journal's format: what an earlier build wrote loads and
//! saves back byte for byte. The fixtures hold every built-in block, custom blocks, unknown tags,
//! and all of them nested in tool results.

use harness_core::Event;
use harness_core::Message;

const MESSAGES: &str = include_str!("fixtures/messages.jsonl");
const EVENTS: &str = include_str!("fixtures/events.jsonl");

/// A message holding the block `json`.
fn message(json: &str) -> serde_json::Result<Message> {
    serde_json::from_str(&format!(r#"{{"role":"user","content":[{json}]}}"#))
}

#[test]
fn journaled_messages_save_back_byte_for_byte() {
    for line in MESSAGES.lines() {
        let message: Message = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&message).unwrap(), line);
    }
}

#[test]
fn journaled_events_save_back_byte_for_byte() {
    for line in EVENTS.lines() {
        let event: Event = serde_json::from_str(line).unwrap();
        assert!(!matches!(event, Event::Unknown(_)), "{line}");
        assert_eq!(serde_json::to_string(&event).unwrap(), line);
    }
}

#[test]
fn a_block_written_in_another_form_saves_in_the_journals() {
    for (written, saved) in [
        // The tag comes first, then a built-in block's own fields in their order.
        (r#"{"text":"hi","type":"text"}"#, r#"{"type":"text","text":"hi"}"#),
        (
            r#"{"type":"tool_use","input":{"b":1,"a":2},"name":"n","id":"i"}"#,
            r#"{"type":"tool_use","id":"i","name":"n","input":{"b":1,"a":2}}"#,
        ),
        (r#"{"type":"text","text":"caf\u00e9","extra":1}"#, r#"{"type":"text","text":"café"}"#),
        (
            r#"{"type":"thinking","text":"hmm"}"#,
            r#"{"type":"thinking","text":"hmm","signature":null}"#,
        ),
        (r#"{"type":"json","value":[1e2,-0.0]}"#, r#"{"type":"json","value":[100.0,-0.0]}"#),
        // Any other block keeps its fields, in their order.
        (r#"{"b":1,"type":"gone","a":2}"#, r#"{"type":"gone","b":1,"a":2}"#),
        (r#"{"type":"","a":1}"#, r#"{"type":"","a":1}"#),
        (r#"{"type":"Text","text":1}"#, r#"{"type":"Text","text":1}"#),
        (
            r#"{"type":"tool_result","is_error":false,"content":[{"b":1,"type":"gone"}],"id":"t"}"#,
            r#"{"type":"tool_result","id":"t","content":[{"type":"gone","b":1}],"is_error":false}"#,
        ),
    ] {
        let message = message(written).unwrap();
        assert_eq!(serde_json::to_string(&message.content[0]).unwrap(), saved);
    }
}

#[test]
fn a_malformed_block_is_an_error_naming_its_position_and_tag() {
    for (block, error) in [
        (r#"{"text":"no tag"}"#, "block 0 (``)"),
        (r#""text""#, "block 0 (``)"),
        (r#"null"#, "block 0 (``)"),
        (r#"{"type":1}"#, "block 0 (``)"),
        (r#"{"type":"text"}"#, "block 0 (`text`): missing field `text`"),
        (r#"{"type":"text","text":1}"#, "block 0 (`text`): invalid type"),
        (r#"{"type":"image","data":"x"}"#, "block 0 (`image`): missing field `media_type`"),
        (r#"{"type":"json"}"#, "block 0 (`json`): missing field `value`"),
        (r#"{"type":"thinking"}"#, "block 0 (`thinking`): missing field `text`"),
        (r#"{"type":"redacted_thinking"}"#, "block 0 (`redacted_thinking`): missing field `data`"),
        (
            r#"{"type":"tool_use","id":"i","name":"n"}"#,
            "block 0 (`tool_use`): missing field `input`",
        ),
        (
            r#"{"type":"tool_result","id":"t","content":[]}"#,
            "block 0 (`tool_result`): missing field `is_error`",
        ),
        (
            r#"{"type":"tool_result","id":"t","is_error":false,"content":[{"type":"gone"},{"type":"text"}]}"#,
            "block 0 (`tool_result`): block 1 (`text`): missing field `text`",
        ),
    ] {
        let err = message(block).err().unwrap_or_else(|| panic!("{block} loaded")).to_string();
        assert!(err.starts_with(error), "{block}: {err}");
    }
}
