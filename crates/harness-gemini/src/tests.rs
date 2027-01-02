use std::sync::Arc;

use futures::StreamExt;
use harness_core::Block;
use harness_core::Content;
use harness_core::Custom;
use harness_core::Delta;
use harness_core::Document;
use harness_core::Effort;
use harness_core::Image;
use harness_core::Json;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::Source;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolChoice;
use harness_core::ToolErrorKind;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_core::Usage;
use harness_provider_http::Reader;
use harness_testing::serve_once;
use serde_json::Value;
use serde_json::json;

use crate::BuildError;
use crate::Gemini;
use crate::GeminiBuilder;
use crate::error::classify;
use crate::streaming::Reply;
use crate::takes_system_input;
use crate::wire;

fn builder() -> GeminiBuilder {
    Gemini::builder().api_key("secret-key").model("gemini-helium")
}

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        messages: messages.into_iter().map(Arc::new).collect(),
        tools: vec![],
        params: ModelParams::new(),
    }
}

fn sent(provider: &Gemini, request: &ModelRequest) -> Value {
    serde_json::to_value(provider.build_wire(request).unwrap()).unwrap()
}

/// The steps that `messages` are sent as.
fn input(messages: Vec<Message>) -> Value {
    sent(&builder().build().unwrap(), &request(messages))["input"].clone()
}

fn assert_unsupported(request: &ModelRequest, needle: &str) {
    let error = builder().build().unwrap().build_wire(request).expect_err("must be refused");
    assert_eq!(error.kind, ProviderErrorKind::Unsupported);
    assert!(error.message.contains(needle), "{error}");
}

fn assistant(content: Content) -> Message {
    Message::new(Role::Assistant, content)
}

fn call(id: &str, name: &str) -> Block {
    ToolUse { id: id.into(), name: name.into(), input: json!({"b": 1, "a": 2}) }.into()
}

fn result(id: &str, content: Content, is_error: bool) -> Message {
    Message::tool_results(vec![ToolResult { id: id.into(), content, is_error, error_kind: None }])
}

fn thought(api: Option<&str>) -> Block {
    let (text, signature) = ("hm".into(), Some("sig".into()));
    Thinking { text, signature, api: api.map(Into::into), unbound: true }.into()
}

fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn user(said: &str) -> Value {
    json!({"type": "user_input", "content": [text(said)]})
}

#[test]
fn the_kind_of_a_failed_call_is_not_sent() {
    let sent = |error_kind| {
        let content = vec![Block::text("boom")];
        let result = ToolResult { id: "c1".into(), content, is_error: true, error_kind };
        let call = assistant(vec![call("c1", "echo")]);
        input(vec![call, Message::tool_results(vec![result])]).to_string()
    };
    let plain = sent(None);
    for kind in [ToolErrorKind::Cancelled, ToolErrorKind::Other("declined".into())] {
        assert_eq!(sent(Some(kind)), plain);
    }
}

#[test]
fn a_turn_with_a_call_is_sent_as_its_steps() {
    let mut request = request(vec![
        Message::system("Be brief."),
        Message::system("Be kind."),
        Message::user("go"),
        assistant(vec![thought(Some("gemini")), Block::text("wait"), call("c", "echo")]),
        result("c", vec![Block::text("ok"), Json { value: json!([1]) }.into()], false),
    ]);
    request.tools.push(ToolSpec {
        name: "echo".into(),
        description: "Echo.".into(),
        input_schema: json!({"type": "object"}),
    });
    assert_eq!(
        sent(&builder().build().unwrap(), &request),
        json!({
            "model": "gemini-helium",
            "system_instruction": "Be brief.\n\nBe kind.",
            "input": [
                user("go"),
                {"type": "thought", "signature": "sig", "summary": [text("hm")]},
                {"type": "model_output", "content": [text("wait")]},
                {"type": "function_call", "id": "c", "name": "echo", "arguments": {"b": 1, "a": 2}},
                {"type": "function_result", "call_id": "c", "name": "echo",
                 "result": [text("ok"), text("[1]")]},
            ],
            "tools": [{"type": "function", "name": "echo", "description": "Echo.",
                       "parameters": {"type": "object"}}],
            "store": false,
            "stream": true,
        })
    );
}

#[test]
fn a_result_names_the_latest_call_with_its_id() {
    let input = input(vec![
        Message::user("go"),
        assistant(vec![call("c", "first")]),
        result("c", vec![], true),
        assistant(vec![call("c", "second")]),
        result("c", vec![], false),
    ]);
    assert_eq!(
        (&input[2], &input[4]),
        (
            &json!({"type": "function_result", "call_id": "c", "name": "first", "is_error": true,
                    "result": "The tool failed without a message."}),
            &json!({"type": "function_result", "call_id": "c", "name": "second", "result": ""}),
        )
    );
    let orphan = request(vec![Message::user("go"), result("c", vec![], false)]);
    assert_unsupported(&orphan, "the call `c`");
}

#[test]
fn only_its_own_reasoning_is_sent_and_a_message_left_empty_is_not() {
    let redacted = |api: Option<&str>| {
        Block::from(RedactedThinking { data: "x".into(), api: api.map(Into::into) })
    };
    let foreign = vec![
        thought(None),
        thought(Some("anthropic")),
        redacted(None),
        redacted(Some("anthropic")),
    ];
    let mut spoke = foreign.clone();
    spoke.push(Block::text("a"));
    let steps = input(vec![
        Message::user("q"),
        assistant(foreign),
        Message::system("s"),
        Message::user("r"),
        assistant(spoke),
        Message::user("t"),
    ]);
    // With the first reply gone, the messages around it are between the same two replies.
    let system = json!({"type": "system_input", "content": [text("s")]});
    let answer = json!({"type": "model_output", "content": [text("a")]});
    assert_eq!(steps, json!([system, user("q"), user("r"), answer, user("t")]));
}

#[test]
fn a_later_system_message_goes_where_the_api_takes_it() {
    let system = |said: &str| json!({"type": "system_input", "content": [text(said)]});
    let answer = || json!({"type": "model_output", "content": [text("a")]});
    let turn = || vec![Message::user("q"), Message::assistant("a")];
    let sent_after = |turn: Vec<Message>, more: Vec<Message>| {
        let before = turn.len();
        let steps = input(turn.into_iter().chain(more).collect());
        Value::from(steps.as_array().unwrap()[before..].to_vec())
    };
    let (s, t, u) = (Message::system("s"), Message::system("t"), Message::user("u"));
    for (more, steps) in [
        (vec![s.clone(), u.clone()], json!([system("s"), user("u")])),
        (vec![s.clone(), u.clone(), t.clone()], json!([system("s\n\nt"), user("u")])),
        (vec![u.clone(), s.clone(), u.clone()], json!([system("s"), user("u"), user("u")])),
        // With nothing from the user after it.
        (vec![s.clone()], json!([user("s")])),
        (vec![s.clone(), Message::assistant("a")], json!([user("s"), answer()])),
    ] {
        assert_eq!(sent_after(turn(), more), steps);
    }

    let called = vec![Message::user("q"), assistant(vec![call("c", "f")])];
    let done = result("c", vec![Block::text("ok")], false);
    let steps = sent_after(called, vec![done, s.clone(), u.clone()]);
    assert_eq!(steps.as_array().unwrap()[1..], [user("s"), user("u")]);

    let provider = builder().system_messages_in_place(false).build().unwrap();
    let messages = turn().into_iter().chain([s, u]).collect();
    let wire = sent(&provider, &request(messages));
    assert_eq!(wire["system_instruction"], "s");
    assert_eq!(wire["input"], json!([user("q"), answer(), user("u")]));
}

#[test]
fn the_user_says_to_continue_where_the_model_takes_over_from_another() {
    let own = || thought(Some(Gemini::API));
    let calls = |id: &str| assistant(vec![thought(Some("anthropic")), call(id, "f")]);
    let goes_on = |id: &str| assistant(vec![own(), call(id, "f"), call("parallel", "f")]);
    let done = |id: &str| result(id, vec![Block::text("ok")], false);
    let (q, s) = (|| Message::user("q"), || Message::system("s"));
    let answer = || Message::assistant("a");
    let users = |messages: Vec<Message>, system_in_place: bool| -> Vec<(usize, String)> {
        let provider = builder().system_messages_in_place(system_in_place).build().unwrap();
        let wire = sent(&provider, &request(messages));
        let steps = wire["input"].as_array().unwrap().iter().enumerate();
        steps
            .filter(|(_, step)| step["type"] == "user_input")
            .map(|(at, step)| (at, step["content"][0]["text"].as_str().unwrap().into()))
            .collect()
    };
    let says = |messages: Vec<Message>, expected: &[(usize, &str)]| {
        let expected: Vec<_> = expected.iter().map(|(at, said)| (*at, said.to_string())).collect();
        assert_eq!(users(messages, true), expected);
    };
    const ON: &str = "Continue from here.";

    let taken_over = vec![q(), calls("1"), done("1"), calls("2"), done("2")];
    says(taken_over.clone(), &[(0, "q"), (5, ON)]);
    // It stays where it is as the conversation goes on.
    let more = [goes_on("3"), done("3"), done("parallel")];
    let went_on: Vec<_> = taken_over.iter().cloned().chain(more).collect();
    says(went_on.clone(), &[(0, "q"), (5, ON)]);
    let next = went_on.into_iter().chain([assistant(vec![own(), Block::text("a")]), q()]);
    says(next.collect(), &[(0, "q"), (5, ON), (13, "q")]);

    // A turn another model finished needs none, and neither does one of this model's own.
    says(vec![q(), calls("1"), done("1"), answer(), q()], &[(0, "q"), (4, "q")]);
    says(vec![q(), goes_on("1"), done("1"), done("parallel")], &[(0, "q")]);
    // A user message after the result is enough, also for what follows, and so is a system message
    // sent as one.
    let asked = vec![q(), calls("1"), done("1"), q(), goes_on("2"), done("2"), done("parallel")];
    says(asked, &[(0, "q"), (3, "q")]);
    says(vec![q(), calls("1"), done("1"), s()], &[(0, "q"), (3, "s")]);
    let system_first = vec![q(), calls("1"), done("1"), s()];
    assert_eq!(users(system_first, false), [(0, "q".into()), (3, ON.into())]);
    // An empty message says nothing.
    says(vec![q(), calls("1"), done("1"), Message::user("")], &[(0, "q"), (3, ON)]);
    // The result may have been answered in another model's words.
    says(vec![q(), calls("1"), done("1"), answer(), goes_on("2")], &[(0, "q"), (4, ON)]);
}

#[test]
fn the_models_that_take_system_input_are_known_by_name() {
    for model in ["gemini-4-carbon", "gemini-4-neon-preview", "models/gemini-helium"] {
        assert!(takes_system_input(model), "{model}");
    }
    for model in ["gemini-3-flash", "gemini-4-other", "tuned"] {
        assert!(!takes_system_input(model), "{model}");
    }
}

#[test]
fn media_is_sent_from_every_source_in_messages_and_in_results() {
    let url = "https://a.b/c?sig=1";
    let file = "https://generativelanguage.googleapis.com/v1beta/files/x";
    let inline = Source::Inline { media_type: "image/png".into(), data: "AAAA".into() };
    let content: Content = vec![
        Image::new(inline).into(),
        Document::new(Source::url(url)).with_title("a").into(),
        Document::new(Source::typed_url("application/pdf", url)).into(),
        Image::new(Source::file(Gemini::API, file)).into(),
    ];
    let media = json!([
        {"type": "image", "data": "AAAA", "mime_type": "image/png"},
        {"type": "document", "uri": url},
        {"type": "document", "uri": url, "mime_type": "application/pdf"},
        {"type": "image", "uri": file},
    ]);
    let steps = input(vec![
        Message::new(Role::User, content.clone()),
        assistant(vec![call("c", "f")]),
        result("c", content, true),
    ]);
    assert_eq!(steps[0]["content"], media);
    assert_eq!((&steps[2]["result"], &steps[2]["is_error"]), (&media, &json!(true)));

    for (source, needle) in [
        (Source::file("anthropic", "f"), "a file of `anthropic`"),
        (Source::reference("r"), "ResolveMedia"),
    ] {
        let message = Message::new(Role::User, vec![Image::new(source).into()]);
        assert_unsupported(&request(vec![message]), needle);
    }
}

#[test]
fn a_block_where_the_api_has_no_place_for_it_is_unsupported() {
    let custom = || Block::from(Custom::new("a.b", json!({})).unwrap());
    let image = || Block::from(Image::new(Source::url("u")));
    for (message, needle) in [
        (Message::new(Role::User, vec![custom()]), "`a.b` block in a user message"),
        (Message::new(Role::User, vec![call("c", "f")]), "`tool_use` block in a user message"),
        (Message::new(Role::System, vec![image()]), "`image` block in a system message"),
        (Message::new(Role::Tool, vec![Block::text("t")]), "`text` block in a tool message"),
        (assistant(vec![image()]), "`image` block in a assistant message"),
        (assistant(vec![custom()]), "`a.b` block"),
    ] {
        assert_unsupported(&request(vec![message]), needle);
    }
}

#[test]
fn empty_text_is_left_out_but_not_the_users_last_word() {
    let steps = input(vec![
        Message::user(""),
        Message::user("q"),
        assistant(vec![Block::text(""), Block::text("a")]),
        Message::user(" "),
    ]);
    let answer = json!({"type": "model_output", "content": [text("a")]});
    assert_eq!(steps, json!([user("q"), answer, user(" ")]));
    let nothing = vec![Message::user("q"), Message::assistant("a"), Message::user("")];
    assert_unsupported(&request(nothing), "empty user message");
}

#[test]
fn every_setting_is_sent() {
    let provider = builder().max_tokens(9).build().unwrap();
    let mut request = request(vec![Message::user("q")]);
    request.params = ModelParams::new()
        .temperature(0.2)
        .stop_sequence("x")
        .tool_choice(ToolChoice::Named("f".into()))
        .effort(Effort::XHigh)
        .extra("generation_config", json!({"seed": 7}))
        .extra("labels", json!({"a": "b"}));
    let wire = serde_json::to_string(&provider.build_wire(&request).unwrap()).unwrap();
    assert!(wire.contains(r#""temperature":0.2,"#), "{wire}");
    let wire: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(
        wire["generation_config"],
        json!({
            "temperature": 0.2, "stop_sequences": ["x"], "max_output_tokens": 9, "seed": 7,
            "tool_choice": {"allowed_tools": {"mode": "any", "tools": ["f"]}},
            "thinking_level": "xhigh",
        })
    );
    assert_eq!(wire["labels"], json!({"a": "b"}));

    request.params = ModelParams::new().tool_choice(ToolChoice::None);
    let choice = |request: &ModelRequest| {
        sent(&builder().build().unwrap(), request)["generation_config"]["tool_choice"].clone()
    };
    assert_eq!(choice(&request), Value::Null, "with no tools");
    let (name, description) = ("f".into(), "F".into());
    request.tools.push(ToolSpec { name, description, input_schema: json!({}) });
    assert_eq!(choice(&request), "none");
    request.params.tool_choice = ToolChoice::Required;
    assert_eq!(choice(&request), "any");
}

#[test]
fn a_setting_the_api_cannot_take_is_unsupported() {
    let config = |config| ModelParams::new().extra("generation_config", config);
    for (params, needle) in [
        (ModelParams::new().disable_thinking(), "thinking off"),
        (ModelParams::new().effort(Effort::Max), "`max`"),
        (ModelParams::new().temperature(f32::NAN), "temperature"),
        (ModelParams::new().extra("store", json!(true)), "`store`"),
        (config(json!(3)), "not an object"),
        (
            config(json!({"thinking_level": "low"})).effort(Effort::Low),
            "`generation_config.thinking_level`",
        ),
    ] {
        let request = ModelRequest { params, ..request(vec![Message::user("q")]) };
        assert_unsupported(&request, needle);
    }
}

#[test]
fn fields_lists_every_serialized_field() {
    let mut request = request(vec![Message::system("s"), Message::user("q")]);
    request.tools.push(ToolSpec {
        name: "f".into(),
        description: "F".into(),
        input_schema: json!({}),
    });
    request.params.temperature = Some(1.0);
    let wire = sent(&builder().build().unwrap(), &request);
    let mut keys: Vec<_> = wire.as_object().unwrap().keys().collect();
    let mut fields = wire::Request::FIELDS.to_vec();
    keys.sort();
    fields.sort();
    assert_eq!(keys, fields);
}

/// What the stream of `events` is read as.
fn read(events: &[Value]) -> Vec<ProviderEvent> {
    let mut reader = Reader::new(Reply::default());
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let mut out = reader.feed(body.as_bytes());
    out.extend(reader.end());
    out
}

fn start(index: u64, step: Value) -> Value {
    json!({"event_type": "step.start", "index": index, "step": step})
}

fn delta(index: u64, delta: Value) -> Value {
    json!({"event_type": "step.delta", "index": index, "delta": delta})
}

fn stop(index: u64) -> Value {
    json!({"event_type": "step.stop", "index": index})
}

fn completed(status: &str) -> Value {
    let usage = json!({"total_input_tokens": 124, "total_cached_tokens": 100,
                       "total_output_tokens": 3, "total_thought_tokens": 776,
                       "total_tokens": 903});
    json!({"event_type": "interaction.completed",
           "interaction": {"id": "v1", "status": status, "usage": usage}})
}

/// The end of an interaction that failed for the reasons in `errors`.
fn failed(errors: Value) -> Value {
    let mut end = completed("failed");
    end["interaction"]["errors"] = errors;
    end
}

fn done(events: &[Value]) -> (Content, StopReason, Usage) {
    match read(events).pop() {
        Some(ProviderEvent::Done { content, stop, usage }) => (content, stop, usage),
        other => panic!("{other:?}"),
    }
}

fn error(events: &[Value]) -> ProviderError {
    match read(events).pop() {
        Some(ProviderEvent::Error(error)) => error,
        other => panic!("{other:?}"),
    }
}

fn function_call(id: &str, arguments: Value) -> Value {
    json!({"type": "function_call", "id": id, "name": "echo", "arguments": arguments})
}

#[test]
fn a_reply_is_read_from_its_steps() {
    let events = [
        json!({"event_type": "interaction.created", "interaction": {"status": "in_progress"}}),
        json!({"event_type": "interaction.status_update", "status": "in_progress"}),
        start(0, json!({"type": "thought", "signature": "", "summary": [text("**Plan**")]})),
        delta(0, json!({"type": "thought_summary", "content": text(" first")})),
        delta(0, json!({"type": "thought_signature", "signature": "sig"})),
        stop(0),
        start(1, json!({"type": "model_output", "content": [text("On")]})),
        delta(1, json!({"type": "text", "text": "e"})),
        delta(1, json!({"type": "text_annotation_delta", "annotations": []})),
        stop(1),
        start(2, function_call("c1", json!({}))),
        delta(2, json!({"type": "arguments_delta", "arguments": "{\"b\":1,"})),
        delta(2, json!({"type": "arguments_delta", "arguments": "\"a\":2}"})),
        stop(2),
        start(3, function_call("c2", json!({"whole": true}))),
        stop(3),
        start(4, json!({"type": "function_call", "id": "c3", "name": "echo"})),
        stop(4),
        json!({"event_type": "later.kind"}),
        completed("requires_action"),
        json!({"event_type": "ignored"}),
    ];
    let read = read(&events);
    let deltas: Vec<_> = read
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::Delta(delta) => Some(delta.clone()),
            _ => None,
        })
        .collect();
    let piece = |json: &str| Delta::ToolInput {
        tool_use: "c1".into(),
        name: "echo".into(),
        json: json.into(),
    };
    assert_eq!(
        deltas,
        [
            Delta::Thinking("**Plan**".into()),
            Delta::Thinking(" first".into()),
            Delta::Text("On".into()),
            Delta::Text("e".into()),
            piece("{\"b\":1,"),
            piece("\"a\":2}"),
        ]
    );
    let (content, stop, usage) = done(&events);
    let call = |id: &str, input| Block::from(ToolUse { id: id.into(), name: "echo".into(), input });
    let thought = Thinking {
        text: "**Plan** first".into(),
        signature: Some("sig".into()),
        api: Some("gemini".into()),
        unbound: true,
    };
    assert_eq!(
        content,
        [
            thought.into(),
            Block::text("One"),
            call("c1", json!({"b": 1, "a": 2})),
            call("c2", json!({"whole": true})),
            call("c3", json!({})),
        ]
    );
    assert_eq!(stop, StopReason::ToolUse);
    let counted = Usage {
        input_tokens: 24,
        cache_read_input_tokens: 100,
        output_tokens: 779,
        ..Usage::default()
    };
    assert_eq!(usage, counted);
}

#[test]
fn arguments_that_are_no_object_are_kept_as_their_text_and_sent_back() {
    let events = [
        start(0, function_call("c", json!({}))),
        delta(0, json!({"type": "arguments_delta", "arguments": "{\"a\":"})),
        stop(0),
        completed("requires_action"),
    ];
    let (content, ..) = done(&events);
    assert_eq!(content[0].as_tool_use().unwrap().input, json!("{\"a\":"));
    let steps = input(vec![Message::user("q"), assistant(content)]);
    assert_eq!(steps[1]["arguments"], json!({"raw_arguments": "{\"a\":"}));
}

#[test]
fn a_reply_cut_short_keeps_its_text_and_no_calls() {
    let thought = |index| {
        let step = json!({"type": "thought", "signature": format!("s{index}")});
        [start(index, step), stop(index)]
    };
    let blocked = json!({"event_type": "error", "error": {"code": "safety", "message": "no"}});
    for (last, reason) in [
        (completed("incomplete"), StopReason::MaxTokens),
        (completed("later_status"), StopReason::Other("later_status".into())),
        (blocked, StopReason::Refusal),
    ] {
        let [a, b] = thought(0);
        let [c, d] = thought(2);
        let (content, stop, _) = done(&[
            a,
            b,
            start(1, json!({"type": "model_output"})),
            delta(1, json!({"type": "text", "text": "some"})),
            c,
            d,
            start(3, function_call("c", json!({"a": 1}))),
            last.clone(),
        ]);
        assert_eq!(stop, reason);
        assert_eq!(content.len(), 2, "{content:?}");
        assert_eq!(content[0].as_thinking().unwrap().signature.as_deref(), Some("s0"));
        assert_eq!(content[1], Block::text("some"));
        assert_eq!(done(&[last]).0, []);
    }
}

#[test]
fn a_reply_that_cannot_be_read_whole_is_an_error() {
    use ProviderErrorKind::*;
    let output = || start(0, json!({"type": "model_output"}));
    let image = json!({"type": "image", "data": "AAAA"});
    let cited = json!({"type": "text", "text": "a", "annotations": [{"type": "url_citation"}]});
    let mut signed = function_call("c", json!({}));
    signed["signature"] = json!("sig");
    for (events, kind, needle) in [
        (vec![], Transport, "ended before"),
        (vec![output(), stop(0)], Transport, "ended before"),
        (vec![json!("[DONE]")], Stream, "malformed event"),
        (vec![json!({"event_type": "step.start"})], Stream, "malformed event"),
        (vec![output(), output()], Stream, "began twice"),
        (vec![output(), stop(0), stop(0)], Stream, "after its end"),
        (vec![stop(0)], Stream, "before its start"),
        (vec![output(), completed("completed")], Stream, "before step 0 did"),
        (vec![completed("requires_action")], Stream, "no function call"),
        (vec![completed("failed")], Server, "`failed`"),
        (vec![completed("cancelled")], Stream, "`cancelled`"),
        (vec![completed("budget_exceeded")], Other, "budget"),
        (vec![completed("requires_continuation")], Unsupported, "65,536"),
        (vec![start(0, signed)], Unsupported, "signature"),
        (vec![start(0, function_call("", json!({})))], Stream, "empty id"),
        (
            vec![start(0, function_call("c", json!({}))), start(1, function_call("c", json!({})))],
            Stream,
            "the id `c`",
        ),
        (vec![start(0, json!({"type": "google_search_call"}))], Unsupported, "google_search_call"),
        (vec![output(), delta(0, image)], Unsupported, "a delta of type `image`"),
        (vec![output(), delta(0, cited)], Unsupported, "cites"),
        (
            vec![output(), delta(0, json!({"type": "arguments_delta", "arguments": "{}"}))],
            Unsupported,
            "`model_output` step",
        ),
        (
            vec![start(0, json!({"type": "model_output", "error": {"code": 13, "message": "m"}}))],
            Stream,
            "in-stream error",
        ),
    ] {
        let error = error(&events);
        assert_eq!(error.kind, kind, "{error} for {events:?}");
        assert!(error.message.contains(needle), "{error} for {events:?}");
    }
    let mut reader = Reader::new(Reply::default());
    let ended = reader.feed(b"data: [DONE]\n\n").pop();
    assert!(matches!(ended, Some(ProviderEvent::Error(e)) if e.kind == Transport));
}

#[test]
fn a_call_the_api_could_not_parse_can_be_retried() {
    let message = "Model generated invalid JSON syntax and the output could not be parsed.";
    let end: Value = json!({"event_type": "interaction.completed", "interaction": {
        "status": "failed",
        "usage": {"total_input_tokens": 3878, "total_output_tokens": 0},
        "errors": [{"code": "malformed_tool_call", "message": message}],
        "object": "interaction", "model": "gemini-helium",
    }});
    let steps = [
        start(0, json!({"type": "thought", "signature": "sig"})),
        stop(0),
        start(1, function_call("c", json!({"a": 1}))),
        stop(1),
        end.clone(),
    ];
    for events in [&steps[4..], &steps[..]] {
        let read = read(events);
        let charged = Usage { input_tokens: 3878, ..Usage::default() };
        assert!(read.iter().any(|e| matches!(e, ProviderEvent::Usage(usage) if *usage == charged)));
        let Some(ProviderEvent::Error(error)) = read.last() else { panic!("{read:?}") };
        assert!(error.is_retryable());
        assert_eq!(
            (error.kind, error.code()),
            (ProviderErrorKind::Server, Some("malformed_tool_call"))
        );
        assert!(error.detail().unwrap().contains(message) && !error.to_string().contains(message));
    }
}

#[test]
fn the_known_one_of_the_reasons_for_a_failure_counts() {
    let reason = |code: &str| json!({"code": code, "message": "m"});
    for (errors, kind, code) in [
        (
            json!([reason("later"), reason("quota_exceeded")]),
            ProviderErrorKind::Other,
            Some("quota_exceeded"),
        ),
        (json!([reason("later")]), ProviderErrorKind::Server, Some("later")),
        (json!([]), ProviderErrorKind::Server, None),
        (json!(null), ProviderErrorKind::Server, None),
    ] {
        let error = error(&[failed(errors)]);
        assert_eq!((error.kind, error.code()), (kind, code));
    }
    let blocked = [
        start(0, json!({"type": "model_output", "content": [text("some")]})),
        failed(json!([reason("later"), reason("safety")])),
    ];
    let (content, stop, _) = done(&blocked);
    assert_eq!((content, stop), (vec![Block::text("some")], StopReason::Refusal));
}

#[test]
fn errors_are_the_same_kind_from_a_response_and_from_a_stream() {
    use ProviderErrorKind::*;
    let overflow = "The input token count exceeds the maximum number of tokens allowed (1048576).";
    let damaged =
        "Unable to process input: the file or media data is empty, corrupted, or malformed.";
    let image = "Unable to process input image. Please retry or report in https://a.b";
    let long = "The document contains 3353 pages which exceeds the supported page limit of 1000.";
    let inline =
        "Unsupported mime_type 'application/zip' in document content. Only application/pdf";
    let unfetched = "Cannot fetch content from the provided URL. Please ensure the URL is valid \
                     and accessible. Status: URL_ERROR-ERROR_OTHER";
    for (status, code, message, kind) in [
        (400, "invalid_request", "m", InvalidRequest),
        (400, "invalid_request", overflow, ContextOverflow),
        (400, "invalid_request", damaged, UnreadableMedia),
        (400, "invalid_request", image, UnreadableMedia),
        (400, "invalid_request", long, UnreadableMedia),
        // Of what a URL holds, and of inline data.
        (400, "invalid_request", "Unsupported MIME type: application/zip", UnreadableMedia),
        (400, "invalid_request", inline, UnreadableMedia),
        (400, "invalid_request", unfetched, InvalidRequest),
        (401, "authentication", "m", Auth),
        (402, "payment_required", "m", Other),
        (429, "rate_limit_exceeded", "m", RateLimited),
        (429, "quota_exceeded", "m", Other),
        (500, "api_error", "m", Server),
        (500, "malformed_function_call", "m", Server),
        (500, "missing_thought_signature", "m", Server),
        (500, "internal_server_error", "m", Server),
        (501, "unimplemented", "m", InvalidRequest),
        (503, "service_unavailable", "m", Overloaded),
    ] {
        let sent = json!({"code": code, "message": message});
        let body = json!({ "error": sent }).to_string();
        let response = classify(ProviderError::http(status, &body), &body);
        let in_stream = error(&[json!({"event_type": "error", "error": sent})]);
        let ended = error(&[failed(json!([sent]))]);
        for error in [response, in_stream, ended] {
            assert_eq!(error.kind, kind, "{error} for {message}");
            assert_eq!(error.code(), Some(code));
            assert!(error.detail().unwrap().contains(message));
            assert!(!error.to_string().contains(message) || message == "m");
        }
    }
    let error = classify(ProviderError::http(502, "<html>"), "<html>");
    assert_eq!((error.kind, error.code()), (Server, None));
}

async fn complete(status: &str, body: Value) -> (Vec<ProviderEvent>, String) {
    let (url, server) = serve_once(status, &body.to_string()).await;
    let provider = builder().base_url(url + "/").build().unwrap();
    let events = provider.complete(request(vec![Message::user("q")])).collect().await;
    (events, server.await.unwrap())
}

#[tokio::test]
async fn a_request_that_a_policy_blocks_is_refused_by_the_model() {
    for code in ["safety", "jailbreak", "prohibited_content", "blocklist"] {
        let blocked = json!({"error": {"code": code, "message": "m"}});
        let (events, received) = complete("400 Bad Request", blocked).await;
        let [ProviderEvent::Done { content, stop, .. }] = &events[..] else {
            panic!("{code}: {events:?}")
        };
        assert!(content.is_empty() && *stop == StopReason::Refusal);
        let received = received.to_lowercase();
        assert!(received.starts_with("post /v1beta/interactions http/1.1"), "{received}");
        assert!(received.contains("x-goog-api-key: secret-key"), "{received}");
    }
}

#[tokio::test]
async fn an_unsupported_request_is_not_sent() {
    let provider = builder().base_url("http://127.0.0.1:1").build().unwrap();
    let mut request = request(vec![Message::user("q")]);
    request.params.disable_thinking = true;
    let events: Vec<_> = provider.complete(request).collect().await;
    assert!(
        matches!(&events[..], [ProviderEvent::Error(e)] if e.kind == ProviderErrorKind::Unsupported)
    );
}

#[test]
fn the_builder_needs_a_key_and_a_model() {
    let model = Gemini::builder().model("m").build();
    assert!(matches!(model, Err(BuildError::MissingCredential)));
    assert!(matches!(Gemini::builder().api_key("k").build(), Err(BuildError::MissingModel)));
    let from = |key: &'static str| {
        GeminiBuilder::from_vars(move |name| {
            assert_eq!(name, "GEMINI_API_KEY");
            Ok(Some(key.into()))
        })
    };
    assert!(from("k").unwrap().model("m").build().is_ok());
    let empty = from("").unwrap().model("m").build();
    assert!(matches!(empty, Err(BuildError::MissingCredential)));
    let shown = format!("{:?}", builder().build().unwrap());
    assert!(shown.contains("gemini-helium") && !shown.contains("secret-key"), "{shown}");
}
