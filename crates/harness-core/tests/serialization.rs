//! Round-trip serialization for standard `Block`/`Event` types and `Arc<Message>` inside
//! `MessageAppended`.

use std::sync::Arc;

use harness_core::Block;
use harness_core::CancelCause;
use harness_core::ErrorKind;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::Limit;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::ProviderErrorKind;
use harness_core::Record;
use harness_core::RedactedThinking;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::Thinking;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::event::AgentFinished;
use harness_core::event::AgentInterrupted;
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use harness_core::event::ModelAttemptDiscarded;
use harness_core::event::ModelCallCompleted;
use harness_core::event::ModelCallStarted;
use harness_core::event::TextDelta;
use harness_core::event::ToolCallCompleted;
use harness_core::event::ToolCallOrigin;
use harness_core::event::ToolCallStarted;
use harness_core::event::ToolInputDelta;
use serde_json::json;

#[test]
fn blocks_round_trip() {
    let v = serde_json::to_value(Block::text("hi")).unwrap();
    assert_eq!(v["type"], "text", "got: {v}");
    assert_eq!(v["text"], "hi");

    let t = Block::Image(harness_core::Image::new(harness_core::Source::Inline {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    }));
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v["type"], "image");

    let t =
        Block::ToolUse(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({"x": 1}) });
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v["type"], "tool_use");
    assert_eq!(v["id"], "c1");

    let t = Block::ToolResult(ToolResult {
        id: "c1".into(),
        content: vec![Block::text("out")],
        is_error: false,
        error_kind: None,
    });
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v["type"], "tool_result");
    assert_eq!(v["is_error"], false);

    let t = harness_core::json_content(json!({"sum": 5})).unwrap().remove(0);
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v, json!({"type": "json", "value": {"sum": 5}}));
    let back: Block = serde_json::from_value(v).unwrap();
    assert_eq!(back.as_json().unwrap().value, json!({"sum": 5}));
    let pairs = std::collections::HashMap::from([((1, 2), "pair")]);
    assert!(harness_core::json_content(pairs).is_err(), "JSON object keys are strings");
}

#[test]
fn events_round_trip_with_stable_tags() {
    let agent = harness_core::AgentId::new();
    let cases: Vec<(&str, serde_json::Value, Event)> = vec![
        (
            "agent_spawned",
            json!({}),
            Event::from(AgentSpawned {
                agent,
                lineage: Lineage::root(),
                policy: "Chat".into(),
                name: None,
                resumed: false,
                after: None,
                tool_use: None,
                lifetime: None,
            }),
        ),
        (
            "agent_finished",
            json!({}),
            Event::from(AgentFinished {
                agent,
                message: None,
                error: None,
                error_kind: None,
                cancel_cause: None,
            }),
        ),
        (
            "model_call_started",
            json!({"turn": 1}),
            Event::from(ModelCallStarted { agent, call: 1, turn: Some(1) }),
        ),
        (
            "text_delta",
            json!({"text": "x"}),
            Event::from(TextDelta { agent, call: 1, text: "x".into() }),
        ),
        (
            "tool_input_delta",
            json!({}),
            Event::from(ToolInputDelta {
                agent,
                call: 1,
                tool_use: "c1".into(),
                name: "echo".into(),
                json: "{\"x\"".into(),
            }),
        ),
        (
            "message_appended",
            json!({}),
            Event::from(MessageAppended {
                agent,
                message: Arc::new(Message::user("hi")),
                usage: None,
                stop: None,
                counted: false,
            }),
        ),
        (
            "tool_call_started",
            json!({"id": "c1", "name": "echo"}),
            Event::from(ToolCallStarted {
                agent,
                tool_use: "c1".into(),
                name: "echo".into(),
                input: serde_json::json!({"x": 1}),
                origin: ToolCallOrigin::Model,
            }),
        ),
        (
            "tool_call_completed",
            json!({"id": "c1", "is_error": false}),
            Event::from(ToolCallCompleted {
                agent,
                tool_use: "c1".into(),
                name: "echo".into(),
                content: vec![harness_core::Block::text("ok")],
                is_error: false,
                origin: ToolCallOrigin::Invoked { parent_call: Some("c0".into()) },
                error_kind: None,
            }),
        ),
        (
            "model_call_completed",
            json!({"turn": 1, "stop": "end_turn"}),
            Event::from(ModelCallCompleted {
                agent,
                call: 1,
                turn: Some(1),
                attempt: None,
                model: None,
                stop: StopReason::EndTurn,
                usage: harness_core::Usage::default(),
            }),
        ),
        (
            "model_attempt_discarded",
            json!({"attempt": 2, "model": "m", "partial": true, "error_kind": "cancelled"}),
            Event::from(ModelAttemptDiscarded {
                agent,
                call: 1,
                turn: None,
                attempt: 2,
                model: "m".into(),
                usage: harness_core::Usage::default(),
                partial: true,
                error: Some("cancelled".into()),
                error_kind: Some(ErrorKind::Cancelled),
            }),
        ),
    ];
    for (tag, _expected_extras, ev) in cases {
        let trait_obj: &Event = &ev;
        let serialized = serde_json::to_value(trait_obj).unwrap();
        assert_eq!(serialized["event"], tag, "tag mismatch for {tag}");
    }
}

#[test]
fn an_interrupted_event_round_trips() {
    let agent = harness_core::AgentId::new();
    let event = Event::from(AgentInterrupted { agent, note: true });
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(value, json!({"event": "interrupted", "agent": agent, "note": true}));
    let Event::AgentInterrupted(back) = serde_json::from_value(value).unwrap() else { panic!() };
    assert_eq!((back.agent, back.note), (agent, true));
    assert!(event.is_durable());
}

#[test]
fn a_checkpoint_journaled_before_interrupts_loads_as_not_interrupted() {
    let agent = harness_core::AgentId::new();
    let checkpoint = json!({
        "event": "context_checkpoint", "agent": agent, "version": 1, "lineage": Lineage::root(),
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        "turn": 0, "last_stop": null,
    });
    let Event::ContextCheckpoint(loaded) = serde_json::from_value(checkpoint.clone()).unwrap()
    else {
        panic!()
    };
    assert!(!loaded.interrupted);
    let saved = serde_json::to_value(Event::from(loaded)).unwrap();
    assert_eq!(saved, checkpoint, "a checkpoint that is not interrupted is written as before");
}

#[test]
fn an_event_that_needs_a_missing_feature_loads_as_unknown_whatever_its_tag() {
    let agent = harness_core::AgentId::new();
    let known = json!({"event": "interrupted", "agent": agent, "note": true, "needs": ["later"]});
    let new = json!({"event": "later", "agent": agent, "needs": ["later", "more"]});
    for (event, needs) in [(known, vec!["later"]), (new, vec!["later", "more"])] {
        let Event::Unknown(unknown) = serde_json::from_value(event.clone()).unwrap() else {
            panic!("{event} was read as an event this build knows")
        };
        assert_eq!(unknown.needs(), needs);
        assert_eq!(serde_json::to_value(Event::Unknown(unknown)).unwrap(), event);
    }
}

#[test]
fn an_event_that_needs_nothing_loads_as_before() {
    let agent = harness_core::AgentId::new();
    let known = json!({"event": "interrupted", "agent": agent, "note": true, "needs": []});
    assert!(matches!(serde_json::from_value(known).unwrap(), Event::AgentInterrupted(_)));
    let new = json!({"event": "later", "agent": agent});
    let Event::Unknown(unknown) = serde_json::from_value(new).unwrap() else { panic!() };
    assert!(unknown.needs().is_empty());
}

#[test]
fn malformed_needs_are_an_error() {
    for tag in ["interrupted", "later"] {
        let event = json!({"event": tag, "agent": null, "needs": "later"});
        let error = serde_json::from_value::<Event>(event).unwrap_err().to_string();
        assert!(error.contains(tag) && error.contains("needs"), "{error}");
    }
}

#[test]
fn an_event_without_a_tag_names_the_missing_tag() {
    let err = serde_json::from_str::<Event>(r#"{"agent": null}"#).unwrap_err();
    assert!(err.to_string().contains("event has no `event` tag"), "{err}");
}

#[test]
fn arc_message_round_trips_inside_message_appended() {
    let m = Arc::new(Message::new(Role::User, vec![Block::text("hi")]));
    let ev = MessageAppended {
        agent: harness_core::AgentId::new(),
        message: m.clone(),
        usage: None,
        stop: None,
        counted: false,
    };
    let event = Event::from(ev);
    let trait_obj: &Event = &event;
    let v = serde_json::to_value(trait_obj).unwrap();
    assert_eq!(v["event"], "message_appended", "got: {v}");
    let s = serde_json::to_string(trait_obj).unwrap();
    let back: MessageAppended = serde_json::from_str(&s).unwrap();
    assert_eq!(back.message.role, Role::User);
    assert_eq!(back.message.text(), "hi");
}

#[test]
fn thinking_blocks_round_trip() {
    let t = Block::Thinking(Thinking {
        text: "hmm".into(),
        signature: Some("sig".into()),
        ..Default::default()
    });
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v, json!({"type": "thinking", "text": "hmm", "signature": "sig"}));
    let back: Block = serde_json::from_value(v).unwrap();
    let back = back.as_thinking().expect("thinking");
    assert_eq!(back.signature.as_deref(), Some("sig"));

    let t = Block::RedactedThinking(RedactedThinking { data: "opaque".into(), api: None });
    let v = serde_json::to_value(&t).unwrap();
    assert_eq!(v, json!({"type": "redacted_thinking", "data": "opaque"}));
    let back: Block = serde_json::from_value(v).unwrap();
    assert_eq!(back.as_redacted_thinking().expect("redacted").data, "opaque");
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
fn a_finish_loads_whatever_kind_of_error_another_build_gave_it() {
    let provider = ErrorKind::Provider;
    for (kind, read) in [
        (json!({"provider": "rate_limited"}), Some(provider(ProviderErrorKind::RateLimited))),
        (json!("shut_down"), Some(ErrorKind::ShutDown)),
        (json!({"provider": "later"}), Some(provider(ProviderErrorKind::Other))),
        (json!("other"), Some(ErrorKind::Other)),
        (json!("later"), Some(ErrorKind::Custom("later".into()))),
        (json!({"later": {"a": 1}}), Some(ErrorKind::Other)),
        (json!(null), None),
    ] {
        let mut event = json!({
            "event": "agent_finished", "agent": harness_core::AgentId::new(), "message": null,
            "error": "e", "error_kind": kind, "cancel_cause": null,
        });
        let Event::AgentFinished(finished) = serde_json::from_value(event.clone()).unwrap() else {
            panic!()
        };
        assert_eq!(finished.error_kind, read, "{kind}");
        // Journaled before kinds were.
        event.as_object_mut().unwrap().remove("error_kind");
        let Event::AgentFinished(old) = serde_json::from_value(event).unwrap() else { panic!() };
        assert_eq!(old.error_kind, None);
    }
}

#[test]
fn error_kinds_round_trip_whatever_the_application_calls_its_own() {
    let custom = |name: &str| ErrorKind::Custom(name.into());
    for (kind, v) in [
        (ErrorKind::Provider(ProviderErrorKind::Server), json!({"provider": "server"})),
        (ErrorKind::Cancelled, json!("cancelled")),
        (ErrorKind::Interrupted, json!("interrupted")),
        (ErrorKind::ShutDown, json!("shut_down")),
        (ErrorKind::BudgetExceeded, json!("budget_exceeded")),
        (ErrorKind::UnexpectedStop, json!("unexpected_stop")),
        (ErrorKind::Journal, json!("journal")),
        (ErrorKind::Other, json!("other")),
        (custom("my_app.queue"), json!("my_app.queue")),
        (custom("journal"), json!({"other": "journal"})),
        (custom("other"), json!({"other": "other"})),
        (custom("provider"), json!("provider")),
        (custom("custom"), json!("custom")),
        (custom(""), json!("")),
    ] {
        assert_eq!(serde_json::to_value(&kind).unwrap(), v);
        assert_eq!(serde_json::from_value::<ErrorKind>(v).unwrap(), kind);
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
        (StopReason::Interrupted, json!("interrupted")),
        (StopReason::ContextOverflow, json!("model_context_window_exceeded")),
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
        cache_creation_1h_input_tokens: 600,
    };
    assert_eq!(usage.total_input(), 1011);
}

#[test]
fn agent_spawned_written_with_a_parent_fails_to_load() {
    let (agent, parent) = (harness_core::AgentId::new(), harness_core::AgentId::new());
    let old = json!({"event": "agent_spawned", "agent": agent, "parent": parent, "policy": "p"});
    let err = serde_json::from_value::<Event>(old).err().unwrap();
    assert!(err.to_string().contains("lineage"), "got: {err}");
}

#[test]
fn agent_spawned_round_trips_its_lineage() {
    let (agent, parent) = (harness_core::AgentId::new(), harness_core::AgentId::new());
    let lineage = Lineage::root().child(parent);
    let event = Event::from(AgentSpawned {
        agent,
        lineage: lineage.clone(),
        policy: "p".into(),
        name: None,
        resumed: true,
        after: None,
        tool_use: Some("toolu_1".into()),
        lifetime: None,
    });
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["lineage"], json!({"ancestors": [parent]}));
    let back: Event = serde_json::from_value(json).unwrap();
    let Event::AgentSpawned(back) = back else { panic!("{back:?}") };
    assert_eq!(back.lineage, lineage);
}

#[test]
fn agent_spawned_journaled_without_a_name_or_lifetime_loads_without_them() {
    let agent = harness_core::AgentId::new();
    let old = json!({"event": "agent_spawned", "agent": agent, "lineage": {"ancestors": []},
        "policy": "p"});
    let event: Event = serde_json::from_value(old).unwrap();
    let Event::AgentSpawned(event) = event else { panic!("{event:?}") };
    assert_eq!((event.name, event.lifetime), (None, None));
}

#[test]
fn agent_spawned_says_what_a_resume_read_only_when_set() {
    let agent = harness_core::AgentId::new();
    let old = json!({"event": "agent_spawned", "agent": agent, "lineage": {"ancestors": []},
        "policy": "p", "resumed": true});
    let event: Event = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&event).unwrap(), old, "absent when not set");
    let Event::AgentSpawned(mut event) = event else { panic!("{event:?}") };
    assert_eq!(event.after, None);

    event.after = Some(u64::MAX);
    let json = serde_json::to_value(Event::from(event.clone())).unwrap();
    assert_eq!(json["after"], u64::MAX);
    assert_eq!(serde_json::from_value::<Event>(json).unwrap(), Event::from(event));
}

#[test]
fn agent_spawned_round_trips_its_lifetime() {
    for (lifetime, text) in
        [(Lifetime::Call, "call"), (Lifetime::Agent, "agent"), (Lifetime::Detached, "detached")]
    {
        let event = Event::from(AgentSpawned {
            agent: harness_core::AgentId::new(),
            lineage: Lineage::root(),
            policy: "p".into(),
            name: None,
            resumed: false,
            after: None,
            tool_use: None,
            lifetime: Some(lifetime),
        });
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["lifetime"], text);
        let Event::AgentSpawned(back) = serde_json::from_value(json).unwrap() else { panic!() };
        assert_eq!(back.lifetime, Some(lifetime));
    }
}

#[test]
fn agent_finished_requires_its_message_and_cancel_cause() {
    let agent = harness_core::AgentId::new();
    let old = json!({"event": "agent_finished", "agent": agent, "message": null, "error": null});
    let err = serde_json::from_value::<Event>(old).err().unwrap();
    assert!(err.to_string().contains("cancel_cause"), "got: {err}");
    let old =
        json!({"event": "agent_finished", "agent": agent, "error": null, "cancel_cause": null});
    let err = serde_json::from_value::<Event>(old).err().unwrap();
    assert!(err.to_string().contains("message"), "got: {err}");

    let finished = Event::from(AgentFinished {
        agent,
        message: None,
        error: Some("the harness is shut down".into()),
        error_kind: None,
        cancel_cause: Some(CancelCause::ShutDown),
    });
    let json = serde_json::to_value(&finished).unwrap();
    assert_eq!(json["cancel_cause"], "shut_down");
    let back: Event = serde_json::from_value(json).unwrap();
    let Event::AgentFinished(back) = back else { panic!("{back:?}") };
    assert_eq!(back.cancel_cause, Some(CancelCause::ShutDown));
}

#[test]
fn a_journaled_agent_finished_with_a_cancel_cause_loads_and_saves_unchanged() {
    for (name, cause) in [
        ("cancelled", CancelCause::Cancelled),
        ("parent_finished", CancelCause::ParentFinished),
        ("shut_down", CancelCause::ShutDown),
    ] {
        let line = format!(
            r#"{{"seq":3,"ts_millis":1700000000000,"event":{{"event":"agent_finished","agent":"0191e4f2-7c1a-7d3e-8a55-2b6f0c9d1e47","message":null,"error":"cancelled","cancel_cause":"{name}"}}}}"#
        );
        let record: Record = serde_json::from_str(&line).unwrap();
        let Event::AgentFinished(finished) = &*record.event else { panic!("{:?}", record.event) };
        assert_eq!(finished.cancel_cause, Some(cause));
        assert_eq!(serde_json::to_string(&record).unwrap(), line);
    }
}

#[test]
fn an_invoked_origin_serializes_its_parent_call_as_parent() {
    let origin = ToolCallOrigin::Invoked { parent_call: Some("c0".into()) };
    let value = serde_json::to_value(&origin).unwrap();
    assert_eq!(value, json!({"kind": "invoked", "parent": "c0"}));
    assert_eq!(serde_json::from_value::<ToolCallOrigin>(value).unwrap(), origin);
}

#[test]
fn a_limit_reads_back_as_itself() {
    let expected = [
        (Limit::Depth, json!("depth")),
        (Limit::LiveAgents, json!("live_agents")),
        (Limit::Tokens, json!("tokens")),
        (Limit::Turns, json!("turns")),
        (Limit::TurnsPerLoop, json!("turns_per_loop")),
        (Limit::Other("turns".into()), json!({ "other": "turns" })),
    ];
    for (limit, wire) in expected {
        assert_eq!(serde_json::to_value(&limit).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Limit>(wire).unwrap(), limit);
    }
}
