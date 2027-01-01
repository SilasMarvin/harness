//! The JSON of messages and events is a journal's format: what an earlier build wrote loads and
//! saves back byte for byte. The fixtures hold every built-in block, custom blocks, unknown tags,
//! and all of them nested in tool results.
#![cfg(feature = "preserve_order")]

use harness_core::Block;
use harness_core::Custom;
use harness_core::CustomBlock;
use harness_core::Event;
use harness_core::Image;
use harness_core::Json;
use harness_core::Message;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::Source;
use harness_core::Thinking;
use harness_core::ToolErrorKind;
use harness_core::ToolResult;
use harness_core::ToolUse;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;

const MESSAGES: &str = include_str!("fixtures/messages.jsonl");
const EVENTS: &str = include_str!("fixtures/events.jsonl");

/// A message holding the block `json`.
fn message(json: &str) -> serde_json::Result<Message> {
    serde_json::from_str(&format!(r#"{{"role":"user","content":[{json}]}}"#))
}

#[derive(Debug, Serialize, Deserialize)]
struct Pin {
    lat: f64,
    lon: f64,
    #[serde(rename = "type_of")]
    kind: Option<String>,
    tags: Vec<serde_json::Value>,
}

impl CustomBlock for Pin {
    const TAG: &'static str = "fixture.pin";
}

/// The blocks each message of every role holds in the fixture.
fn blocks() -> Vec<Block> {
    let custom = |tag: &str, data| Block::Custom(Custom::new(tag, data).unwrap());
    let numbers = json!({"z": 1, "a": [1, 2.5, 1.0, -3, u64::MAX, null, true], "type": "text"});
    let input = json!({"z": {"b": 1, "a": 2}, "a": []});
    let raw = json!("not json");
    let pin = Pin { lat: 51.5, lon: -0.1, kind: None, tags: vec![json!({"type": "text", "n": 3})] };
    vec![
        Block::text("hi \"q\" \\ \n é 🦀 \u{1}"),
        Block::text(""),
        Image::new(Source::Inline { media_type: "image/png".into(), data: "AAAA".into() }).into(),
        Json { value: numbers }.into(),
        Json { value: json!(null) }.into(),
        ToolUse { id: "c1".into(), name: "echo".into(), input }.into(),
        ToolUse { id: "c2".into(), name: "raw".into(), input: raw }.into(),
        Thinking { text: "hmm".into(), signature: Some("sig".into()), ..Default::default() }.into(),
        Thinking { text: "hmm".into(), ..Default::default() }.into(),
        RedactedThinking { data: "opaque".into(), api: None }.into(),
        Block::custom(&pin).unwrap(),
        custom("fixture.unit", json!({})),
        custom("fixture.score", json!({"value": 3})),
        custom("gone_block", json!({"z": 1, "a": {"type": "image", "y": [1]}, "m": "n"})),
        custom("gone_empty", json!({})),
    ]
}

#[test]
fn blocks_built_now_are_written_as_the_journaled_ones() {
    let mut nested = blocks();
    nested.push(
        ToolResult { id: "inner".into(), content: blocks(), is_error: true, error_kind: None }
            .into(),
    );
    let messages = [
        Message::new(Role::System, blocks()),
        Message::new(Role::User, blocks()),
        Message::new(Role::Assistant, blocks()),
        Message::new(Role::User, Vec::new()),
        Message::tool_results(vec![
            ToolResult { id: "c1".into(), content: nested, is_error: false, error_kind: None },
            ToolResult { id: "c2".into(), content: Vec::new(), is_error: true, error_kind: None },
        ]),
    ];
    for (message, line) in messages.iter().zip(MESSAGES.lines()) {
        assert_eq!(serde_json::to_string(message).unwrap(), line);
        assert_eq!(&serde_json::from_str::<Message>(line).unwrap(), message);
    }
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
fn a_field_added_since_is_written_only_when_it_is_set() {
    let url = "https://a.b/c";
    let api = || Some("gemini".to_string());
    let thinking = Thinking { text: "hm".into(), signature: None, api: api(), unbound: true };
    let result = |error_kind| {
        ToolResult { id: "t".into(), content: Vec::new(), is_error: true, error_kind }.into()
    };
    let other = |name: &str| Some(ToolErrorKind::Other(name.into()));
    let blocks: [(Block, &str); 9] = [
        (result(None), r#"{"type":"tool_result","id":"t","content":[],"is_error":true}"#),
        (
            result(Some(ToolErrorKind::UnknownOutcome)),
            r#"{"type":"tool_result","id":"t","content":[],"is_error":true,"error_kind":"unknown_outcome"}"#,
        ),
        (
            result(other("declined")),
            r#"{"type":"tool_result","id":"t","content":[],"is_error":true,"error_kind":"declined"}"#,
        ),
        (
            result(other("cancelled")),
            r#"{"type":"tool_result","id":"t","content":[],"is_error":true,"error_kind":{"other":"cancelled"}}"#,
        ),
        (Image::new(Source::url(url)).into(), r#"{"type":"image","url":"https://a.b/c"}"#),
        (
            Image::new(Source::typed_url("image/png", url)).into(),
            r#"{"type":"image","url":"https://a.b/c","media_type":"image/png"}"#,
        ),
        (
            thinking.into(),
            r#"{"type":"thinking","text":"hm","signature":null,"api":"gemini","unbound":true}"#,
        ),
        (
            Thinking { api: api(), ..Default::default() }.into(),
            r#"{"type":"thinking","text":"","signature":null,"api":"gemini"}"#,
        ),
        (
            RedactedThinking { data: "x".into(), api: api() }.into(),
            r#"{"type":"redacted_thinking","data":"x","api":"gemini"}"#,
        ),
    ];
    for (block, json) in blocks {
        assert_eq!(serde_json::to_string(&block).unwrap(), json);
        assert_eq!(message(json).unwrap().content, [block]);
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
fn a_malformed_block_is_an_error_naming_its_tag() {
    for (block, error) in [
        (r#"{"text":"no tag"}"#, "block has no `type` tag"),
        (r#""text""#, "a block must be a JSON object"),
        (r#"null"#, "a block must be a JSON object"),
        (r#"{"type":1}"#, "block tag must be a string, got: 1"),
        (r#"{"type":"text"}"#, "block `text`: missing field `text`"),
        (r#"{"type":"text","text":1}"#, "block `text`: invalid type"),
        (r#"{"type":"image","data":"x"}"#, "block `image`: missing field `media_type`"),
        (
            r#"{"type":"image","media_type":"image/png"}"#,
            "block `image`: missing field `data`, `url`, `file_id` or `reference`",
        ),
        (r#"{"type":"image","file_id":"f"}"#, "block `image`: missing field `api`"),
        (
            r#"{"type":"attached_document","url":"u","reference":"r"}"#,
            "block `attached_document`: more than one of the fields",
        ),
        (r#"{"type":"json"}"#, "block `json`: missing field `value`"),
        (r#"{"type":"thinking"}"#, "block `thinking`: missing field `text`"),
        (r#"{"type":"redacted_thinking"}"#, "block `redacted_thinking`: missing field `data`"),
        (r#"{"type":"tool_use","id":"i","name":"n"}"#, "block `tool_use`: missing field `input`"),
        (
            r#"{"type":"tool_result","id":"t","content":[]}"#,
            "block `tool_result`: missing field `is_error`",
        ),
        (
            r#"{"type":"tool_result","id":"t","is_error":false,"content":[{"type":"gone"},{"type":"text"}]}"#,
            "block `tool_result`: block `text`: missing field `text`",
        ),
    ] {
        let err = message(block).err().unwrap_or_else(|| panic!("{block} loaded")).to_string();
        assert!(err.starts_with(error), "{block}: {err}");
    }
}
