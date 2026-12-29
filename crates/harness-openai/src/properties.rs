//! Property tests of reading a stream: whatever the server sends, the result is the reply its
//! chunks describe, or an error. Likewise a request holds the whole history, or is refused.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;

use harness_core::Block;
use harness_core::Content;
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

use crate::OpenAI;
use crate::reader::Reader;
use crate::reader::Reply as _;
use crate::reader::Room;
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

/// `deltas` and then `finish_reason` as server-sent events, with the line end drawn.
fn encode(tc: &TestCase, deltas: &[Value], finish_reason: Option<&str>) -> Vec<u8> {
    let end = pick(tc, &["\n", "\r\n", "\r"]);
    let mut out = pick(tc, &["", "\u{feff}", ": hello\n\n"]).to_string();
    for delta in deltas {
        let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]});
        out += &format!("data: {chunk}{end}{end}");
    }
    if let Some(finish_reason) = finish_reason {
        let chunk = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}]});
        out += &format!("data: {chunk}{end}{end}");
    }
    out += &format!("data: [DONE]{end}{end}");
    out.into_bytes()
}

/// How a server says which call a piece of a tool call belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Numbering {
    /// An index per call, as OpenAI does.
    ByCall,
    /// Index 0 for every call.
    Zero,
    /// No index.
    Missing,
}

/// The deltas of a well-formed reply that finished, and its text and tool uses, the latter as
/// (id, input).
fn draw_reply(tc: &TestCase) -> (Vec<Value>, String, Vec<(String, Value)>) {
    let mut deltas = vec![json!({"role": "assistant", "content": ""})];
    let pieces = tc.draw(gs::vecs(gs::text().max_size(6)).max_size(4));
    deltas.extend(pieces.iter().map(|p| json!({"content": p})));
    let numbering = pick(tc, &[Numbering::ByCall, Numbering::Zero, Numbering::Missing]);
    let mut uses = Vec::new();
    let mut calls: Vec<Vec<Value>> = Vec::new();
    for i in 0..below(tc, 4) {
        let input = json!({"text": tc.draw(gs::text().max_size(8)), "n": i});
        let id = format!("c{i}");
        let index = match numbering {
            Numbering::ByCall => json!(i),
            Numbering::Zero => json!(0),
            Numbering::Missing => json!(null),
        };
        let mut call = vec![json!({"index": index, "id": id, "type": "function",
                                   "function": {"name": "f", "arguments": ""}})];
        let text: Vec<char> = input.to_string().chars().collect();
        let size = 1 + below(tc, 9);
        call.extend(text.chunks(size).map(|piece| {
            json!({"index": index, "function": {"arguments": piece.iter().collect::<String>()}})
        }));
        // Taken from the end.
        call.reverse();
        calls.push(call);
        uses.push((id, input));
    }
    // Calls with an index of their own may be interleaved once each has begun.
    if numbering == Numbering::ByCall {
        deltas.extend(calls.iter_mut().filter_map(Vec::pop).map(|p| json!({"tool_calls": [p]})));
    }
    while !calls.is_empty() {
        let from = if numbering == Numbering::ByCall { below(tc, calls.len()) } else { 0 };
        match calls[from].pop() {
            Some(piece) => deltas.push(json!({"tool_calls": [piece]})),
            None => drop(calls.remove(from)),
        }
    }
    (deltas, pieces.concat(), uses)
}

/// Any delta, sound or not.
fn draw_delta(tc: &TestCase) -> Value {
    let piece = || {
        let mut piece = json!({"function": {
            "arguments": pick(tc, &["", "{", "}", "{}", "{\"a\":", "1}", "\"", "[1]", " "]),
        }});
        if below(tc, 3) != 0 {
            piece["index"] = json!(pick(tc, &[0, 1, 2, u64::MAX]));
        }
        if below(tc, 2) == 0 {
            piece["id"] = json!(pick(tc, &["a", "b", "c", "d", ""]));
            piece["function"]["name"] = json!(pick(tc, &["f", "g", ""]));
        }
        piece
    };
    match below(tc, 10) {
        0 => json!({"content": pick(tc, &["", "a", "é"])}),
        1 => json!({"refusal": pick(tc, &["", "no"])}),
        2 => json!({"reasoning_content": "t"}),
        3 => pick(tc, &[json!({"role": "user"}), json!({"audio": {}}), json!(3), json!(null)]),
        4 => json!({"tool_calls": [piece(), piece()]}),
        _ => json!({"tool_calls": [piece()]}),
    }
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
    let finished = matches!(stop, StopReason::EndTurn | StopReason::ToolUse);
    assert!(finished || ids.is_empty(), "{stop} with {ids:?}");
    Some((message, stop))
}

#[hegel::test(test_cases = 1000)]
fn a_well_formed_reply_is_read_exactly_however_it_is_cut(tc: TestCase) {
    let (deltas, text, uses) = draw_reply(&tc);
    let finish_reason = pick(&tc, &["stop", "tool_calls"]);
    let bytes = encode(&tc, &deltas, Some(finish_reason));
    let (message, _) = check(read(&bytes, &draw_cuts(&tc, bytes.len()))).expect("a reply");
    assert_eq!(message.text(), text);
    let got: Vec<_> = message.tool_uses().iter().map(|t| (t.id.clone(), t.input.clone())).collect();
    assert_eq!(got, uses);
}

#[hegel::test(test_cases = 1000)]
fn a_truncated_reply_is_an_error(tc: TestCase) {
    let (deltas, ..) = draw_reply(&tc);
    let bytes = encode(&tc, &deltas, Some("stop"));
    // The last event ends at the first byte of its blank line, which may be `\r\n`.
    let whole = if bytes.ends_with(b"\r\n") { bytes.len() - 1 } else { bytes.len() };
    let at = below(&tc, whole);
    assert!(check(read(&bytes[..at], &draw_cuts(&tc, at))).is_none());
}

#[hegel::test(test_cases = 5000)]
fn deltas_in_any_order_give_what_they_say_or_an_error(tc: TestCase) {
    let deltas: Vec<Value> = (0..below(&tc, 9)).map(|_| draw_delta(&tc)).collect();
    let reasons = [None, Some("stop"), Some("tool_calls"), Some("length"), Some(""), Some("odd")];
    let bytes = encode(&tc, &deltas, pick(&tc, &reasons));
    let whole = read(&bytes, &[]);
    assert_eq!(format!("{whole:?}"), format!("{:?}", read(&bytes, &draw_cuts(&tc, bytes.len()))),);
    let Some((message, _)) = check(whole) else { return };

    let said =
        |field: &str| -> String { deltas.iter().filter_map(|d| d[field].as_str()).collect() };
    let texts = [said("content"), said("refusal")].into_iter().filter(|t| !t.is_empty());
    assert_eq!(message.text(), texts.collect::<Vec<_>>().join("\n"));

    // Every call that was named is there, and no argument went missing.
    let uses = message.tool_uses();
    if !uses.is_empty() {
        let pieces: Vec<&Value> =
            deltas.iter().filter_map(|d| d["tool_calls"].as_array()).flatten().collect();
        let ids: HashSet<&str> =
            pieces.iter().filter_map(|p| p["id"].as_str()).filter(|id| !id.is_empty()).collect();
        assert_eq!(uses.iter().map(|t| t.id.as_str()).collect::<HashSet<_>>(), ids);
        let mut sent: Vec<char> = pieces
            .iter()
            .flat_map(|p| p["function"]["arguments"].as_str().unwrap().chars())
            .filter(|c| c.is_ascii_digit())
            .collect();
        let mut kept: Vec<char> = uses
            .iter()
            .flat_map(|t| t.input.to_string().chars().collect::<Vec<_>>())
            .filter(char::is_ascii_digit)
            .collect();
        sent.sort_unstable();
        kept.sort_unstable();
        assert_eq!(kept, sent);
    }
}

#[hegel::test(test_cases = 3000)]
fn damaged_bytes_never_panic(tc: TestCase) {
    let mut bytes = if tc.draw(gs::booleans()) {
        tc.draw(gs::binary().max_size(200))
    } else {
        encode(&tc, &draw_reply(&tc).0, Some("stop"))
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
    let call = |fields: Value| json!({"tool_calls": [fields]});
    let endless: [&dyn Fn(u64) -> Value; 6] = [
        &|_| json!({"content": "x"}),
        &|_| json!({"refusal": "x"}),
        &|_| json!({"reasoning_content": "x"}),
        &|_| call(json!({"index": 0, "function": {"arguments": " "}})),
        &|_| call(json!({"index": 0, "function": {"name": "f"}})),
        &|i| call(json!({"index": i})),
    ];
    for delta in endless {
        let mut reply = Reply::with_room(Room::of(1000));
        let mut read = |i| {
            let chunk = json!({"choices": [{"index": 0, "delta": delta(i)}]});
            reply.read(&chunk.to_string(), &mut Vec::new())
        };
        assert!((0..1001).any(|i| read(i).is_err()), "{}", delta(0));
    }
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
static PROVIDER: LazyLock<OpenAI> =
    LazyLock::new(|| OpenAI::builder().api_key("k").model("m").build().unwrap());

#[hegel::test(test_cases = 3000)]
fn a_history_is_sent_whole_or_refused(tc: TestCase) {
    let (messages, marks) = draw_history(&tc);
    let request = ModelRequest { messages, tools: Vec::new(), params: ModelParams::new() };
    let wire = match PROVIDER.build_wire(&request) {
        Ok(wire) => serde_json::to_value(wire).unwrap(),
        Err(e) => return assert_eq!(e.kind, ProviderErrorKind::Unsupported),
    };
    let mut sent = wire["messages"].as_array().unwrap().iter();
    for (role, marks) in marks {
        // Each tool result is a message of its own, holding the marks of its id and two blocks.
        let (role, messages) = match role {
            Role::System => ("system", vec![marks]),
            Role::User => ("user", vec![marks]),
            Role::Assistant if marks.is_empty() => continue,
            Role::Assistant => ("assistant", vec![marks]),
            Role::Tool => ("tool", marks.chunks(3).map(<[String]>::to_vec).collect()),
        };
        for marks in messages {
            let message = sent.next().expect("a message for each");
            assert_eq!(message["role"], role);
            let text = message.to_string();
            for mark in marks {
                assert_eq!(text.matches(&mark).count(), 1, "{mark} in {text}");
            }
        }
    }
    assert!(sent.next().is_none());
}
