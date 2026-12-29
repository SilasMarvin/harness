//! Property tests of reading a stream: whatever the server sends, the result is the reply its
//! events describe, or an error. Likewise a request holds the whole history, or is refused.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;

use harness_core::Block;
use harness_core::Content;
use harness_core::Delta;
use harness_core::Image;
use harness_core::Json;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::Text;
use harness_core::Thinking;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::UnknownBlock;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::Value;
use serde_json::json;

use crate::Anthropic;
use crate::reader::Reader;
use crate::reader::Reply as _;
use crate::reader::Room;
use crate::streaming::Reply;

const STOP_REASONS: [&str; 8] = [
    "end_turn",
    "tool_use",
    "max_tokens",
    "stop_sequence",
    "refusal",
    "pause_turn",
    "end_turn_", // unknown
    "interrupted",
];

fn pick<T: Clone>(tc: &TestCase, of: &[T]) -> T {
    of[below(tc, of.len())].clone()
}

fn below(tc: &TestCase, end: usize) -> usize {
    tc.draw(gs::integers::<usize>().min_value(0).max_value(end - 1))
}

/// What reading `bytes` in pieces cut at `cuts` gives.
fn read(bytes: &[u8], cuts: &[usize]) -> Vec<ProviderEvent> {
    let mut reader = Reader::new(Reply::default());
    let mut out = Vec::new();
    let mut from = 0;
    for &to in cuts.iter().chain([&bytes.len()]) {
        out.extend(reader.feed(&bytes[from..to]));
        from = to;
    }
    out.extend(reader.end());
    out
}

fn draw_cuts(tc: &TestCase, len: usize) -> Vec<usize> {
    let mut cuts = tc.draw(gs::vecs(gs::integers::<usize>().max_value(len)).max_size(12));
    cuts.sort_unstable();
    cuts
}

/// `events` as server-sent events, with the line end and extra fields drawn.
fn encode(tc: &TestCase, events: &[Value]) -> Vec<u8> {
    let end = pick(tc, &["\n", "\r\n", "\r"]);
    let mut out = pick(tc, &["", "\u{feff}", ": hello\n\n"]).to_string();
    for event in events {
        if tc.draw(gs::booleans()) {
            out += &format!("event: {}{end}: comment{end}", event["type"].as_str().unwrap());
        }
        out += &format!("data: {event}{end}{end}");
    }
    out.into_bytes()
}

/// A block of a well-formed reply: its events, for index `i`, and the block they make.
fn draw_block(tc: &TestCase, i: usize) -> (Vec<Value>, Value) {
    let pieces = tc.draw(gs::vecs(gs::text().max_size(6)).max_size(4));
    let whole = pieces.concat();
    let deltas = |field: &str, kind: &str, pieces: &[String]| -> Vec<Value> {
        pieces.iter().map(|p| json!({"type": kind, field: p})).collect()
    };
    let (start, deltas, block) = match below(tc, 5) {
        0 => (
            json!({"type": "text", "text": ""}),
            deltas("text", "text_delta", &pieces),
            json!({"type": "text", "text": whole}),
        ),
        1 => {
            let mut deltas = deltas("thinking", "thinking_delta", &pieces);
            deltas.push(json!({"type": "signature_delta", "signature": "sig"}));
            (
                json!({"type": "thinking", "thinking": "", "signature": ""}),
                deltas,
                json!({"type": "thinking", "text": whole, "signature": "sig"}),
            )
        }
        2 => (
            json!({"type": "redacted_thinking", "data": whole}),
            vec![],
            json!({"type": "redacted_thinking", "data": whole}),
        ),
        kind => {
            let kind = if kind == 3 { "tool_use" } else { "server_tool_use" };
            let input = json!({"text": whole, "n": i});
            let text: Vec<char> = input.to_string().chars().collect();
            let size = 1 + below(tc, 9);
            let pieces: Vec<String> = text.chunks(size).map(|c| c.iter().collect()).collect();
            let id = format!("t{i}");
            (
                json!({"type": kind, "id": id, "name": "f", "input": {}}),
                deltas("partial_json", "input_json_delta", &pieces),
                json!({"type": kind, "id": id, "name": "f", "input": input}),
            )
        }
    };
    let mut events =
        vec![json!({"type": "content_block_start", "index": i, "content_block": start})];
    events.extend(
        deltas
            .iter()
            .map(|delta| json!({"type": "content_block_delta", "index": i, "delta": delta})),
    );
    events.push(json!({"type": "content_block_stop", "index": i}));
    (events, block)
}

/// The events of a well-formed reply that finished, and its content.
fn draw_reply(tc: &TestCase) -> (Vec<Value>, Vec<Value>) {
    let mut events = vec![json!({"type": "message_start", "message": {"role": "assistant"}})];
    let mut content = Vec::new();
    for i in 0..below(tc, 5) {
        let (block_events, block) = draw_block(tc, i);
        events.extend(block_events);
        content.push(block);
        if tc.draw(gs::booleans()) {
            events.push(json!({"type": pick(tc, &["ping", "some_future_event"])}));
        }
    }
    let stop_reason = pick(tc, &["end_turn", "tool_use", "pause_turn"]);
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}}));
    events.push(json!({"type": "message_stop"}));
    (events, content)
}

/// Any event, sound or not. `next` is the index a new block should have.
fn draw_event(tc: &TestCase, next: &mut u64) -> Value {
    let index = match below(tc, 10) {
        0 => pick(tc, &[0, 1, 2, u64::MAX, 1 << 40]),
        1 => *next,
        _ => next.saturating_sub(1),
    };
    let json_piece = || pick(tc, &["", "{", "}", "{}", "{\"a\":", "1}", "\"", "[1]", " "]);
    match below(tc, 12) {
        0..3 => {
            let id = pick(tc, &["a", "b", "c", "d", "e", "f", ""]);
            let block = match below(tc, 8) {
                0 => json!({"type": "text", "text": "x"}),
                1 => json!({"type": "thinking", "thinking": "h"}),
                2 => json!({"type": "redacted_thinking", "data": "r"}),
                3 => json!({"type": "server_tool_use", "id": id, "name": "s", "input": {}}),
                4 => pick(
                    tc,
                    &[json!({"type": "image"}), json!({}), json!(3), json!({"type": "tool_use"})],
                ),
                _ => json!({"type": "tool_use", "id": id, "name": "f",
                            "input": pick(tc, &[json!({}), json!({"z": 1}), json!(null)])}),
            };
            let index = if below(tc, 8) == 0 { index } else { *next };
            *next += u64::from(index == *next);
            json!({"type": "content_block_start", "index": index, "content_block": block})
        }
        3..7 => {
            let delta = match below(tc, 10) {
                0..3 => json!({"type": "text_delta", "text": pick(tc, &["", "a", "é"])}),
                3 => json!({"type": "thinking_delta", "thinking": "t"}),
                4 => json!({"type": "signature_delta", "signature": "s"}),
                5 => pick(tc, &[json!({"type": "citations_delta"}), json!({}), json!([])]),
                _ => json!({"type": "input_json_delta", "partial_json": json_piece()}),
            };
            json!({"type": "content_block_delta", "index": index, "delta": delta})
        }
        7..9 => json!({"type": "content_block_stop", "index": index}),
        9 => json!({"type": "message_delta", "delta": {"stop_reason": pick(tc, &STOP_REASONS)}}),
        10 => json!({"type": "message_stop"}),
        _ => pick(
            tc,
            &[
                json!({"type": "ping"}),
                json!({"type": "message_start", "message": {}}),
                json!({"type": "error", "error": {"type": "api_error", "message": "m"}}),
                json!({"type": "message_delta", "delta": {}, "usage": {"output_tokens": u64::MAX}}),
                json!({"type": "message_delta", "delta": {}, "usage": {"output_tokens": -1}}),
            ],
        ),
    }
}

/// Whether the model said all it meant to.
fn finished(stop: &StopReason) -> bool {
    matches!(stop, StopReason::EndTurn | StopReason::ToolUse | StopReason::Pause)
}

/// Checks that `events` ends in its only `Done` or `Error`, and that a `Done` can be appended to a
/// history. Returns the finished reply.
fn check(events: Vec<ProviderEvent>) -> Option<(Message, StopReason)> {
    let last = events.len() - 1;
    let ends = events.iter().position(|e| !matches!(e, ProviderEvent::Delta(_)));
    assert_eq!(ends, Some(last), "{events:?}");
    let ProviderEvent::Done { content, stop, .. } = events.into_iter().next_back()? else {
        return None;
    };
    let message = Message::new(Role::Assistant, content);
    let mut ids = HashSet::new();
    for tool_use in message.tool_uses() {
        assert!(!tool_use.id.is_empty() && !tool_use.name.is_empty(), "{tool_use:?}");
        assert!(ids.insert(&tool_use.id), "two tool uses have the id {}", tool_use.id);
        assert!(tool_use.input.is_object(), "{tool_use:?}");
    }
    assert!(finished(&stop) || ids.is_empty(), "{stop} with {ids:?}");
    Some((message, stop))
}

#[hegel::test(test_cases = 1000)]
fn a_well_formed_reply_is_read_exactly_however_it_is_cut(tc: TestCase) {
    let (events, expected) = draw_reply(&tc);
    let bytes = encode(&tc, &events);
    let cuts = draw_cuts(&tc, bytes.len());
    let read = read(&bytes, &cuts);
    let streamed: String = read
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::Delta(Delta::Text(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let (message, _) = check(read).expect("a reply");
    let content = serde_json::to_value(&message.content).unwrap();
    assert_eq!(content, json!(expected));
    let text = message.content.iter().filter_map(|b| b.as_any().downcast_ref::<Text>());
    assert_eq!(streamed, text.map(|t| t.text.as_str()).collect::<String>());
}

#[hegel::test(test_cases = 1000)]
fn a_truncated_reply_is_an_error(tc: TestCase) {
    let (events, _) = draw_reply(&tc);
    let bytes = encode(&tc, &events);
    // The last event ends at the first byte of its blank line, which may be `\r\n`.
    let whole = if bytes.ends_with(b"\r\n") { bytes.len() - 1 } else { bytes.len() };
    let at = below(&tc, whole);
    assert!(check(read(&bytes[..at], &draw_cuts(&tc, at))).is_none());
}

#[hegel::test(test_cases = 5000)]
fn events_in_any_order_give_what_they_say_or_an_error(tc: TestCase) {
    let mut next = 0;
    let mut events = Vec::new();
    if below(&tc, 20) != 0 {
        events.push(json!({"type": "message_start", "message": {}}));
    }
    for _ in 0..below(&tc, 14) {
        events.push(draw_event(&tc, &mut next));
    }
    if tc.draw(gs::booleans()) {
        events.extend((0..next).map(|i| json!({"type": "content_block_stop", "index": i})));
        let delta = json!({"stop_reason": pick(&tc, &STOP_REASONS)});
        events.push(json!({"type": "message_delta", "delta": delta}));
    }
    events.push(json!({"type": "message_stop"}));
    let bytes = encode(&tc, &events);
    let whole = read(&bytes, &[]);
    assert_eq!(format!("{whole:?}"), format!("{:?}", read(&bytes, &draw_cuts(&tc, bytes.len()))),);
    let Some((message, stop)) = check(whole) else { return };

    // The text and tool input the events hold, by block.
    let end = events.iter().position(|e| e["type"] == "message_stop").unwrap();
    let mut blocks: Vec<(Value, String)> = Vec::new();
    for event in &events[..end] {
        if event["type"] == "content_block_start" {
            let block = &event["content_block"];
            blocks.push((block.clone(), block["text"].as_str().unwrap_or_default().into()));
        } else if event["type"] == "content_block_delta" {
            let delta = &event["delta"];
            let piece = delta["text"].as_str().or(delta["partial_json"].as_str());
            blocks[event["index"].as_u64().unwrap() as usize].1 += piece.unwrap_or_default();
        }
    }
    let of = |kind: &'static str| blocks.iter().filter(move |(b, _)| b["type"] == kind).cloned();
    let text: String = of("text").map(|(_, text)| text).collect();
    let got = message.content.iter().filter_map(|b| b.as_any().downcast_ref::<Text>());
    assert_eq!(got.map(|t| t.text.as_str()).collect::<String>(), text);
    if !finished(&stop) {
        return;
    }
    let uses: Vec<Value> = of("tool_use")
        .map(|(block, json)| match json.as_str() {
            "" => block["input"].clone(),
            json => serde_json::from_str(json).unwrap(),
        })
        .collect();
    let got: Vec<Value> = message.tool_uses().iter().map(|t| t.input.clone()).collect();
    assert_eq!(got, uses);
}

#[hegel::test(test_cases = 3000)]
fn damaged_bytes_never_panic(tc: TestCase) {
    let mut bytes = if tc.draw(gs::booleans()) {
        tc.draw(gs::binary().max_size(200))
    } else {
        let (events, _) = draw_reply(&tc);
        encode(&tc, &events)
    };
    for _ in 0..below(&tc, 4) {
        let from = below(&tc, bytes.len() + 1);
        let to = from + below(&tc, bytes.len() - from + 1).min(8);
        bytes.splice(from..to, tc.draw(gs::binary().max_size(4)));
    }
    let cuts = draw_cuts(&tc, bytes.len());
    check(read(&bytes, &cuts));
}

#[test]
fn a_reply_that_never_ends_runs_out_of_room() {
    let start = |i: usize, block: Value| {
        json!({"type": "content_block_start", "index": i, "content_block": block}).to_string()
    };
    let delta = |delta: Value| {
        json!({"type": "content_block_delta", "index": 0, "delta": delta}).to_string()
    };
    let tool = json!({"type": "tool_use", "id": "a", "name": "f", "input": {}});
    let other = json!({"type": "server_tool_use", "id": "a", "name": "f"});
    let input = delta(json!({"type": "input_json_delta", "partial_json": " "}));
    for (block, endless) in [
        (json!({"type": "text", "text": ""}), delta(json!({"type": "text_delta", "text": "x"}))),
        (
            json!({"type": "thinking", "thinking": ""}),
            delta(json!({"type": "thinking_delta", "thinking": "x"})),
        ),
        (tool, input.clone()),
        (other, input),
    ] {
        let mut reply = Reply::with_room(Room::of(1000));
        let mut read = |event: &str| reply.read(event, &mut Vec::new());
        read(r#"{"type":"message_start","message":{}}"#).unwrap();
        read(&start(0, block)).unwrap();
        assert!((0..1000).any(|_| read(&endless).is_err()), "{endless}");
    }
    let mut reply = Reply::with_room(Room::of(1000));
    let mut read = |event: &str| reply.read(event, &mut Vec::new());
    read(r#"{"type":"message_start","message":{}}"#).unwrap();
    let text = json!({"type": "text", "text": ""});
    assert!((0..1000).any(|i| read(&start(i, text.clone())).is_err()));
}

/// Any block, holding `mark` once.
fn draw_marked(tc: &TestCase, mark: &str) -> Box<dyn Block> {
    let mark = mark.to_string();
    match below(tc, 9) {
        0 => Box::new(Json { value: json!({"v": mark}) }),
        1 => Box::new(Image { media_type: "image/png".into(), data: mark }),
        2 => Box::new(Thinking { text: mark, signature: None }),
        3 => Box::new(Thinking { text: mark, signature: Some("sig".into()) }),
        4 => Box::new(RedactedThinking { data: mark }),
        5 => Box::new(ToolUse { id: mark, name: "f".into(), input: json!({}) }),
        6 => Box::new(UnknownBlock::from_json(json!({"type": "odd", "v": mark})).unwrap()),
        _ => Box::new(Text { text: mark }),
    }
}

/// A history of any shape, and the marks its blocks hold, by message.
fn draw_history(tc: &TestCase) -> (Vec<Arc<Message>>, Vec<(Role, Vec<String>)>) {
    let mut messages = Vec::new();
    let mut marks = Vec::new();
    for m in 0..below(tc, 5) {
        let role = pick(tc, &[Role::System, Role::User, Role::Assistant, Role::Tool]);
        let mut content = Content::new();
        let mut held = Vec::new();
        for b in 0..below(tc, 4) {
            let mark = |part: &str| format!("<{m}.{b}{part}>");
            if role == Role::Tool || below(tc, 10) == 0 {
                let parts = ["a", "b"].map(mark);
                let result = parts.iter().map(|mark| draw_marked(tc, mark)).collect();
                let is_error = tc.draw(gs::booleans());
                content.push(Box::new(ToolResult { id: mark(""), content: result, is_error }));
                held.push(mark(""));
                held.extend(parts);
            } else {
                content.push(draw_marked(tc, &mark("")));
                held.push(mark(""));
            }
        }
        messages.push(Arc::new(Message::new(role, content)));
        marks.push((role, held));
    }
    (messages, marks)
}

/// Built once, since building an HTTP client loads the system's certificates.
static PROVIDER: LazyLock<Anthropic> =
    LazyLock::new(|| Anthropic::builder().api_key("k").model("m").max_tokens(1).build().unwrap());

#[hegel::test(test_cases = 3000)]
fn a_history_is_sent_whole_or_refused(tc: TestCase) {
    let (messages, marks) = draw_history(&tc);
    let request = ModelRequest { messages, tools: Vec::new(), params: ModelParams::new() };
    let wire = match PROVIDER.build_wire(&request) {
        Ok(wire) => serde_json::to_value(wire).unwrap(),
        Err(e) => return assert_eq!(e.kind, ProviderErrorKind::Unsupported),
    };
    let mut sent = wire["messages"].as_array().unwrap().iter();
    let mut system = wire["system"].as_str().unwrap_or_default();
    for (role, marks) in marks {
        let role = match role {
            Role::System => {
                for mark in marks {
                    system = system.split_once(&mark).expect("in order").1;
                }
                continue;
            }
            Role::Assistant if marks.is_empty() => continue,
            Role::Assistant => "assistant",
            Role::User | Role::Tool => "user",
        };
        let message = sent.next().expect("a message for each");
        assert_eq!(message["role"], role);
        let content = message["content"].to_string();
        for mark in &marks {
            assert_eq!(content.matches(mark).count(), 1, "{mark} in {content}");
        }
        assert!(marks.iter().map(|mark| content.find(mark)).is_sorted(), "{content}");
    }
    assert!(sent.next().is_none());
}
