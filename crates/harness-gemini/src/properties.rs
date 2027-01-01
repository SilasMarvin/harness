//! Property tests: whatever the API sends, the result is the reply its events describe, or an
//! error. Likewise a request holds the whole history but for reasoning that is not this API's, in
//! an order the API takes, or is refused.

use std::sync::Arc;
use std::sync::LazyLock;

use harness_core::Block;
use harness_core::Content;
use harness_core::Custom;
use harness_core::Document;
use harness_core::Image;
use harness_core::Json;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::Source;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_provider_http::Reader;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::Value;
use serde_json::json;

use crate::Gemini;
use crate::streaming::Reply;

fn below(tc: &TestCase, end: usize) -> usize {
    tc.draw(gs::integers::<usize>().min_value(0).max_value(end - 1))
}

fn pick<T: Clone>(tc: &TestCase, of: &[T]) -> T {
    of[below(tc, of.len())].clone()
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

fn encode(events: &[Value]) -> Vec<u8> {
    events.iter().map(|event| format!("event: e\ndata: {event}\n\n")).collect::<String>().into()
}

fn completed(status: &str) -> Value {
    json!({"event_type": "interaction.completed", "interaction": {"status": status}})
}

/// The pieces of `text`, cut where drawn.
fn pieces(tc: &TestCase, text: &str) -> Vec<String> {
    let text: Vec<char> = text.chars().collect();
    text.chunks(1 + below(tc, 9)).map(|piece| piece.iter().collect()).collect()
}

/// The events of a well-formed reply that finished, without the last, and its content.
fn draw_reply(tc: &TestCase) -> (Vec<Value>, Content) {
    let (mut events, mut content) = (Vec::new(), Content::new());
    for index in 0..below(tc, 6) {
        let said = tc.draw(gs::text().min_size(1).max_size(12));
        let text = |text: &str| json!({"type": "text", "text": text});
        let (step, deltas, block): (_, Vec<Value>, Block) = match below(tc, 3) {
            0 => (
                json!({"type": "model_output"}),
                pieces(tc, &said).iter().map(|piece| text(piece)).collect(),
                Block::text(said),
            ),
            1 => {
                let signature = format!("s{index}");
                let summaries = pieces(tc, &said);
                let summaries = summaries
                    .iter()
                    .map(|piece| json!({"type": "thought_summary", "content": text(piece)}));
                let signed = json!({"type": "thought_signature", "signature": signature});
                let block = Thinking {
                    text: said.clone(),
                    signature: Some(signature),
                    api: Some("gemini".into()),
                    unbound: true,
                };
                (json!({"type": "thought"}), summaries.chain([signed]).collect(), block.into())
            }
            _ => {
                let (id, input) = (format!("c{index}"), json!({"said": said, "n": index}));
                let whole = tc.draw(gs::booleans());
                let arguments = if whole { input.clone() } else { json!({}) };
                let deltas = pieces(tc, &if whole { String::new() } else { input.to_string() });
                let deltas =
                    deltas.iter().map(|p| json!({"type": "arguments_delta", "arguments": p}));
                (
                    json!({"type": "function_call", "id": id, "name": "f", "arguments": arguments}),
                    deltas.collect(),
                    ToolUse { id, name: "f".into(), input }.into(),
                )
            }
        };
        events.push(json!({"event_type": "step.start", "index": index, "step": step}));
        events.extend(
            deltas.iter().map(|d| json!({"event_type": "step.delta", "index": index, "delta": d})),
        );
        events.push(json!({"event_type": "step.stop", "index": index}));
        content.push(block);
    }
    (events, content)
}

/// Checks that `events` ends in its only `Done` or `Error`, and that a `Done` can be appended to a
/// history. Returns the finished reply.
fn check(events: Vec<ProviderEvent>) -> Option<(Content, StopReason)> {
    let goes_on =
        |e: &ProviderEvent| matches!(e, ProviderEvent::Delta(_) | ProviderEvent::Usage(_));
    assert_eq!(events.iter().position(|e| !goes_on(e)), Some(events.len() - 1), "{events:?}");
    let ProviderEvent::Done { content, stop, .. } = events.into_iter().next_back()? else {
        return None;
    };
    let calls: Vec<_> = content.iter().filter_map(Block::as_tool_use).collect();
    for (at, call) in calls.iter().enumerate() {
        assert!(!call.id.is_empty() && !call.name.is_empty(), "{call:?}");
        assert!(calls[..at].iter().all(|other| other.id != call.id), "{calls:?}");
        assert!(call.input.is_object() || call.input.is_string(), "{call:?}");
    }
    assert!(calls.is_empty() || stop == StopReason::ToolUse, "{stop} with {calls:?}");
    Some((content, stop))
}

#[hegel::test(test_cases = 1000)]
fn a_well_formed_reply_is_read_exactly_however_it_is_cut(tc: TestCase) {
    let (mut events, content) = draw_reply(&tc);
    let calls = content.iter().any(|block| block.as_tool_use().is_some());
    events.push(completed(if calls { "requires_action" } else { "completed" }));
    let bytes = encode(&events);
    let (read, _) = check(read(&bytes, &draw_cuts(&tc, bytes.len()))).expect("a reply");
    assert_eq!(read, content);
}

#[hegel::test(test_cases = 1000)]
fn a_truncated_reply_is_an_error(tc: TestCase) {
    let (mut events, _) = draw_reply(&tc);
    events.push(completed("completed"));
    let bytes = encode(&events);
    let at = below(&tc, bytes.len());
    assert!(check(read(&bytes[..at], &draw_cuts(&tc, at))).is_none());
}

/// Any event, sound or not.
fn draw_event(tc: &TestCase) -> Value {
    let text = json!({"type": "text", "text": pick(tc, &["", "a", "é"])});
    let index = pick(tc, &[json!(0), json!(1), json!(u64::MAX), json!(null)]);
    match below(tc, 9) {
        0..3 => {
            let id = pick(tc, &["a", "b", ""]);
            let step = pick(
                tc,
                &[
                    json!({"type": "model_output", "content": [text]}),
                    json!({"type": "thought", "summary": [text]}),
                    json!({"type": "function_call", "id": id, "name": "f", "arguments": {}}),
                    json!({"type": "function_call", "id": id, "name": "f", "arguments": [1]}),
                    json!({"type": "odd"}),
                    json!(3),
                ],
            );
            json!({"event_type": "step.start", "index": index, "step": step})
        }
        3..6 => {
            let piece = pick(tc, &["", "{", "}", "{}", "[1]", "\""]);
            let delta = pick(
                tc,
                &[
                    text.clone(),
                    json!({"type": "thought_summary", "content": text}),
                    json!({"type": "thought_signature", "signature": "s"}),
                    json!({"type": "arguments_delta", "arguments": piece}),
                    json!({"type": "odd"}),
                    json!(null),
                ],
            );
            json!({"event_type": "step.delta", "index": index, "delta": delta})
        }
        6..8 => json!({"event_type": "step.stop", "index": index}),
        _ => pick(tc, &[json!({"event_type": "odd"}), json!([]), json!({"event_type": "error"})]),
    }
}

#[hegel::test(test_cases = 5000)]
fn events_in_any_order_give_a_sound_reply_or_an_error(tc: TestCase) {
    let mut events: Vec<Value> = (0..below(&tc, 9)).map(|_| draw_event(&tc)).collect();
    events.push(completed(pick(
        &tc,
        &["completed", "requires_action", "incomplete", "failed", "odd"],
    )));
    let bytes = encode(&events);
    let whole = read(&bytes, &[]);
    let cut = read(&bytes, &draw_cuts(&tc, bytes.len()));
    assert_eq!(format!("{whole:?}"), format!("{cut:?}"));
    check(whole);
}

#[hegel::test(test_cases = 3000)]
fn damaged_bytes_never_panic(tc: TestCase) {
    let mut bytes = encode(&draw_reply(&tc).0);
    for _ in 0..below(&tc, 4) {
        let from = below(&tc, bytes.len() + 1);
        let to = from + below(&tc, bytes.len() - from + 1).min(8);
        bytes.splice(from..to, tc.draw(gs::binary().max_size(4)));
    }
    check(read(&bytes, &draw_cuts(&tc, bytes.len())));
}

/// Any block, holding `mark` once, and whether the API is to be sent it.
fn draw_marked(tc: &TestCase, mark: &str) -> (Block, bool) {
    let mark = mark.to_string();
    let block = match below(tc, 11) {
        0 => Json { value: json!({"v": mark}) }.into(),
        1 => Image::new(Source::Inline { media_type: "image/png".into(), data: mark }).into(),
        2 => Document::new(Source::typed_url("application/pdf", mark)).into(),
        3 => ToolUse { id: mark, name: "f".into(), input: json!({}) }.into(),
        4 => Custom::new("odd", json!({"v": mark})).unwrap().into(),
        5 => RedactedThinking { data: mark, api: Some("other".into()) }.into(),
        6 | 7 => {
            let api = pick(tc, &[None, Some("other"), Some("gemini")]).map(String::from);
            let unbound = api.as_deref() == Some("gemini");
            Thinking { text: mark, signature: Some("sig".into()), api, unbound }.into()
        }
        _ => Block::text(mark),
    };
    let own = match &block {
        Block::Thinking(thinking) => thinking.unbound,
        Block::RedactedThinking(_) => false,
        _ => true,
    };
    (block, own)
}

/// Built once, since building an HTTP client loads the system's certificates.
static PROVIDER: LazyLock<Gemini> =
    LazyLock::new(|| Gemini::builder().api_key("k").model("gemini-helium").build().unwrap());

#[hegel::test(test_cases = 3000)]
fn a_history_is_sent_whole_or_refused(tc: TestCase) {
    let mut messages: Vec<Arc<Message>> = Vec::new();
    let mut marks: Vec<(String, bool)> = Vec::new();
    for m in 0..below(&tc, 8) {
        let calls: Vec<String> = messages
            .last()
            .map(|m| m.tool_uses().iter().map(|call| call.id.clone()).collect())
            .unwrap_or_default();
        let role = match calls.is_empty() {
            true => pick(&tc, &[Role::System, Role::User, Role::Assistant]),
            false => Role::Tool,
        };
        let mut content = Content::new();
        if role == Role::Tool {
            for (b, id) in calls.into_iter().enumerate() {
                let mark = format!("<{m}.{b}r>");
                let (block, own) = draw_marked(&tc, &mark);
                let is_error = tc.draw(gs::booleans());
                content.push(
                    ToolResult { id, content: vec![block], is_error, error_kind: None }.into(),
                );
                marks.push((mark, own));
            }
        } else {
            for b in 0..below(&tc, 4) {
                let mark = format!("<{m}.{b}>");
                let text = role != Role::Assistant && below(&tc, 4) != 0;
                let drawn = if text { (Block::text(&mark), true) } else { draw_marked(&tc, &mark) };
                content.push(drawn.0);
                marks.push((mark, drawn.1));
            }
        }
        messages.push(Arc::new(Message::new(role, content)));
    }
    let request = ModelRequest { messages, tools: vec![], params: ModelParams::new() };
    let wire = match PROVIDER.build_wire(&request) {
        Ok(wire) => serde_json::to_value(wire).unwrap(),
        Err(e) => return assert_eq!(e.kind, ProviderErrorKind::Unsupported),
    };
    let sent = wire.to_string();
    let steps = wire["input"].as_array().unwrap();
    for (mark, own) in marks {
        // The result of a call names it again.
        let answers = steps.iter().filter(|step| step["call_id"] == mark.as_str()).count();
        assert_eq!(sent.matches(&mark).count(), usize::from(own) + answers, "{mark} in {sent}");
    }
    let kinds: Vec<&str> = steps.iter().map(|step| step["type"].as_str().unwrap()).collect();
    for (at, _) in kinds.iter().enumerate().filter(|(_, kind)| **kind == "system_input") {
        let after_output =
            at == 0 || matches!(kinds[at - 1], "model_output" | "thought" | "function_call");
        assert!(after_output && kinds.get(at + 1) == Some(&"user_input"), "{kinds:?}");
    }
}
