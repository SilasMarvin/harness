use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Content;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Limit;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::event::DropReason;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::Serving;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;
use tokio::sync::Notify;

fn text(text: &str) -> Content {
    vec![Block::text(text)]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_ends_when_its_inbox_is_closed() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let handle = harness.spawn(agent).execute().await.unwrap();
    handle.close_inbox();
    let events = harness_testing::drain_events(rx, 1, Duration::from_secs(3)).await;
    let saw_finished = events.iter().any(|e| matches!(e.as_ref(), Event::AgentFinished(_)));
    assert!(saw_finished, "Service agent should emit AgentFinished when its inbox closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn service_two_agents_exchange_messages() {
    let a_provider = Arc::new(ScriptedProvider::new(vec![Step::text("reply-a")]));
    let b_provider = Arc::new(ScriptedProvider::new(vec![Step::text("reply-b")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let a_agent = Agent::new(a_provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let b_agent = Agent::new(b_provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let a_handle = harness.spawn(a_agent).execute().await.unwrap();
    let b_handle = harness.spawn(b_agent).execute().await.unwrap();
    let a_id = a_handle.id();
    let b_id = b_handle.id();
    main.send(a_id, text("hi a")).unwrap();
    a_handle.close_inbox();
    b_handle.close_inbox();
    let events = harness_testing::drain_events(rx, 2, Duration::from_secs(3)).await;
    let mut a_finished = false;
    let mut b_finished = false;
    for ev in &events {
        if let Event::AgentFinished(af) = ev.as_ref() {
            if af.agent == a_id {
                a_finished = true;
            } else if af.agent == b_id {
                b_finished = true;
            }
        }
    }
    assert!(
        a_finished && b_finished,
        "both Service agents should finish (got a={a_finished} b={b_finished})"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn service_calls_model_again_after_tool_dispatch() {
    // A delivery whose first model response is a tool call must be followed by
    // another model call that sees the tool result, before the closed inbox ends the service.
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "echo", json!({"text": "ping"})),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))))
        .tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).execute().await.unwrap();
    main.send(handle.id(), text("use echo")).unwrap();
    main.close_inbox(handle.id()).unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Service must finish once its inbox is closed")
        .unwrap();
    assert_eq!(msg.text(), "done");
    assert_eq!(provider.calls(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn close_then_join_ends_a_service_after_its_queued_work() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("answered")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let handle = harness
        .spawn(Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns()))))))
        .execute()
        .await;
    let handle = handle.unwrap();
    main.send(handle.id(), text("question")).unwrap();
    handle.close_inbox();
    let err = main.send(handle.id(), text("too late")).unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "{err:?}");

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("a closed service finishes")
        .unwrap();
    assert_eq!(msg.text(), "answered");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_answers_requests_and_keeps_serving_after_a_failed_turn() {
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::error("boom"), Step::text("answered")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let service = harness
        .spawn(Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns()))))))
        .execute()
        .await;
    let service = service.unwrap();
    let to = service.id();

    let failed = main.request(to, text("first"), Duration::from_secs(3)).await;
    assert!(
        matches!(&failed, Err(Error::ErrorReply(e)) if matches!(&**e, Error::Provider(p) if p.message.contains("boom"))),
        "the failed turn's error is the reply: {failed:?}"
    );
    let answered = main.request(to, text("second"), Duration::from_secs(3)).await.unwrap();
    assert_eq!(answered.text(), "answered");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn max_turns_fails_only_that_delivery() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "echo", json!({"text": "a"})),
        Step::text("fine"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent = Agent::new(
        provider,
        Arc::new(Service::new(Arc::new(Chat::new(Turns {
            max_turns: NonZeroU32::new(1),
            ..turns()
        })))),
    )
    .tool(Arc::new(EchoTool));
    let service = harness.spawn(agent).execute().await.unwrap();
    let to = service.id();

    let limited = main.request(to, text("loop"), Duration::from_secs(3)).await;
    assert!(
        matches!(&limited, Err(Error::ErrorReply(e)) if matches!(**e, Error::BudgetExceeded { limit: Limit::TurnsPerLoop, max: 1, .. })),
        "got: {limited:?}"
    );
    let fine = main.request(to, text("again"), Duration::from_secs(3)).await.unwrap();
    assert_eq!(fine.text(), "fine");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_answers_its_seed_before_any_delivery() {
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::text("seed answered"), Step::text("second")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let service = harness.spawn(agent).prompt("first").execute().await.unwrap();
    let reply = main.request(service.id(), text("next"), Duration::from_secs(3)).await;
    assert_eq!(reply.unwrap().text(), "second");
    let roles: Vec<harness_core::Role> =
        provider.requests()[1].messages.iter().map(|m| m.role).collect();
    use harness_core::Role::*;
    assert_eq!(roles, [User, Assistant, User], "the seed was answered on its own");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_skips_a_request_withdrawn_before_its_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("served")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    let to = reservation.id();
    let gave_up = main.request(to, text("early"), Duration::from_millis(10)).await;
    assert!(matches!(gave_up, Err(Error::TimedOut)));

    let agent = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let service = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();
    let reply = main.request(to, text("late"), Duration::from_secs(3)).await.unwrap();
    assert_eq!(reply.text(), "served");
    assert_eq!(provider.calls(), 1, "the withdrawn request was never served");
    assert!(service.snapshot().history.iter().all(|m| m.text() != "early"));
    harness.shutdown().await;
    let mut dropped = Vec::new();
    while let Ok(event) = events.recv().await {
        if let Event::DeliveryDropped(d) = event.as_ref() {
            dropped.push((d.agent, d.from, d.correlation.is_some(), d.reason));
        }
    }
    assert_eq!(dropped, [(service.id(), main.id(), true, DropReason::Withdrawn)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_resumed_mid_tool_finishes_its_seed_and_serves_past_it_if_that_turn_fails() {
    use harness_core::Role::*;
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let interrupted = vec![
        Arc::new(harness_core::Message::user("seed")),
        Arc::new(harness_core::Message::new(
            Assistant,
            vec![harness_core::Block::ToolUse(harness_core::ToolUse {
                id: "c1".into(),
                name: "echo".into(),
                input: json!({"text": "x"}),
            })],
        )),
        Arc::new(harness_core::Message::tool_results(vec![harness_core::ToolResult {
            id: "c1".into(),
            content: text("interrupted"),
            is_error: true,
            error_kind: None,
        }])),
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("seed answered")]));
    let agent = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let service = harness.spawn(agent).seed(interrupted.clone()).execute().await.unwrap();
    service.close_inbox();
    assert_eq!(service.join().await.unwrap().text(), "seed answered");
    assert_eq!(provider.calls(), 1);

    let failing = Arc::new(ScriptedProvider::new(vec![Step::error("boom"), Step::text("next")]));
    let agent = Agent::new(failing, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let service = harness.spawn(agent).seed(interrupted).execute().await.unwrap();
    let reply = harness.endpoint().request(service.id(), text("q"), Duration::from_secs(3)).await;
    assert_eq!(reply.unwrap().text(), "next", "a failed seed is served past");
    service.close_inbox();
    assert_eq!(service.join().await.unwrap().text(), "next");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_serves_past_a_prompt_whose_turn_fails() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "echo", json!({"text": "a"})),
        Step::text("answered"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let policy =
        Service::new(Arc::new(Chat::new(Turns { max_turns: NonZeroU32::new(1), ..turns() })));
    let agent = Agent::new(provider, Arc::new(policy)).tool(Arc::new(EchoTool));
    let service = harness.spawn(agent).prompt("loop").execute().await.unwrap();
    let reply = harness.endpoint().request(service.id(), text("q"), Duration::from_secs(3)).await;
    assert_eq!(reply.unwrap().text(), "answered");
    service.close_inbox();
    assert_eq!(service.join().await.unwrap().text(), "answered");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_resumed_service_does_not_repeat_a_turn_that_stopped_short() {
    let harness = Harness::builder(Arc::new(harness_testing::MemoryJournal::new())).build();
    for stop in [
        StopReason::EndTurn,
        StopReason::StopSequence,
        StopReason::MaxTokens,
        StopReason::Refusal,
        StopReason::Other("unknown".into()),
        StopReason::ToolUse,
    ] {
        let provider =
            Arc::new(ScriptedProvider::new([Step::text("saved reply").stop(stop.clone())]));
        let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
        let first = harness.spawn(agent).prompt("go").execute().await.unwrap();
        first.close_inbox();
        let first_result = first.join().await;

        let provider = Arc::new(ScriptedProvider::new([]));
        let agent =
            Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))));
        let resumed = harness.resume(first.id(), agent).execute().await.unwrap();
        resumed.close_inbox();
        let resumed_result = resumed.join().await;
        assert_eq!(provider.calls(), 0, "a saved reply must not be sampled again");
        match stop {
            StopReason::EndTurn | StopReason::StopSequence => {
                assert_eq!(first_result.unwrap().text(), "saved reply");
                assert_eq!(resumed_result.unwrap().text(), "saved reply");
            }
            _ => {
                assert_eq!(first_result.unwrap().text(), "", "the short reply is served past");
                assert_eq!(resumed_result.unwrap().text(), "", "the short reply is not an answer");
            }
        }
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn a_service_resumed_after_a_failed_delivery_turn_serves_the_next_delivery() {
    let harness = Harness::builder(Arc::new(harness_testing::MemoryJournal::new())).build();
    let provider =
        Arc::new(ScriptedProvider::new([Step::text("refused").stop(StopReason::Refusal)]));
    let first = harness
        .spawn(Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns()))))))
        .execute()
        .await
        .unwrap();
    let failed = harness.endpoint().request(first.id(), text("one"), Duration::from_secs(3)).await;
    assert!(
        matches!(&failed, Err(Error::ErrorReply(e)) if matches!(**e, Error::UnexpectedStop(StopReason::Refusal))),
        "{failed:?}"
    );
    first.close_inbox();
    first.join().await.unwrap();

    let provider = Arc::new(ScriptedProvider::new([Step::text("two answered")]));
    let resumed = harness
        .resume(
            first.id(),
            Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns()))))),
        )
        .execute()
        .await
        .unwrap();
    let reply = harness.endpoint().request(resumed.id(), text("two"), Duration::from_secs(3)).await;
    assert_eq!(harness_core::render_text(reply.unwrap().content()), "two answered");
    resumed.close_inbox();
    assert_eq!(resumed.join().await.unwrap().text(), "two answered");
    assert_eq!(provider.calls(), 1);
    harness.shutdown().await;
}

fn rate_limited() -> Step {
    Step::provider_error(ProviderError::new(ProviderErrorKind::RateLimited, "slow down"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_with_only_instructions_waits_for_a_delivery() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("hello")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))))
        .instructions("be brief");
    let service = harness.spawn(agent).execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.calls(), 0, "instructions alone ask for nothing");

    let main = harness.endpoint();
    let reply = main.request(service.id(), text("hi"), Duration::from_secs(3)).await;
    assert_eq!(reply.unwrap().text(), "hello");
    let roles: Vec<Role> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::System, Role::User]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_service_serves_past_restored_input_that_fails_again() {
    let harness = Harness::builder(Arc::new(harness_testing::MemoryJournal::new())).build();
    let main = harness.endpoint();
    let provider = Arc::new(ScriptedProvider::new([rate_limited()]));
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let first = harness.spawn(agent).execute().await.unwrap();
    main.send(first.id(), text("one")).unwrap();
    first.close_inbox();
    first.join().await.unwrap();

    let provider = Arc::new(ScriptedProvider::new([rate_limited(), Step::text("two answered")]));
    let agent = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let resumed = harness.resume(first.id(), agent).execute().await.unwrap();
    let reply = main.request(resumed.id(), text("two"), Duration::from_secs(3)).await;
    assert_eq!(reply.unwrap().text(), "two answered");
    resumed.close_inbox();
    assert_eq!(resumed.join().await.unwrap().text(), "two answered");
    let texts: Vec<String> = provider.requests()[0].messages.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["one"], "the restored input was served first");
    assert_eq!(provider.calls(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_service_serves_past_the_input_it_was_resumed_with_when_it_fails() {
    let harness = Harness::builder(Arc::new(harness_testing::MemoryJournal::new())).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("first answered")]));
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let first = harness.spawn(agent).prompt("first").execute().await.unwrap();
    first.close_inbox();
    first.join().await.unwrap();

    let provider = ScriptedProvider::new([rate_limited(), Step::text("answered")]);
    let agent =
        Agent::new(Arc::new(provider), Arc::new(Service::new(Arc::new(Chat::new(turns())))));
    let resumed = harness.resume(first.id(), agent).prompt("again").execute().await.unwrap();
    let reply = harness.endpoint().request(resumed.id(), text("q"), Duration::from_secs(3)).await;
    assert_eq!(reply.unwrap().text(), "answered");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_appends_the_message_its_delivery_hook_builds() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("hello")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let policy = Service::new(Arc::new(Chat::new(turns())))
        .delivery_message(|d| Message::user(format!("{}: {}", d.from(), d.text())).with_id("m1"));
    let service = harness.spawn(Agent::new(provider.clone(), Arc::new(policy))).execute().await;
    let reply = main.request(service.unwrap().id(), text("hi"), Duration::from_secs(3)).await;
    assert_eq!(reply.unwrap().text(), "hello");
    let user = &provider.requests()[0].messages[0];
    assert_eq!((user.role, user.text()), (Role::User, format!("{}: hi", main.id())));
    assert_eq!(user.id.as_deref(), Some("m1"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_continues_a_cut_off_reply_up_to_the_bound() {
    for (max, expected) in [(1, Ok("tial")), (0, Err(()))] {
        let provider = Arc::new(ScriptedProvider::new([
            Step::text("par").stop(StopReason::MaxTokens),
            Step::text("tial"),
        ]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent =
            Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(continuing(max))))));
        let service = harness.spawn(agent).execute().await.unwrap();
        let reply =
            harness.endpoint().request(service.id(), text("q"), Duration::from_secs(3)).await;
        match expected {
            Ok(answer) => assert_eq!(reply.unwrap().text(), answer),
            Err(()) => {
                assert!(
                    matches!(&reply, Err(Error::ErrorReply(e)) if matches!(**e, Error::UnexpectedStop(StopReason::MaxTokens))),
                    "{reply:?}"
                )
            }
        }
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batching_service_serves_every_queued_delivery_in_one_turn() {
    for (batch, calls) in [(true, 1), (false, 3)] {
        let provider = Arc::new(ScriptedProvider::new([
            Step::text("one"),
            Step::text("two"),
            Step::text("three"),
        ]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let main = harness.endpoint();
        let reservation = harness.reserve_inbox();
        main.send(reservation.id(), text("a")).unwrap();
        let policy = if batch {
            Service::new(Arc::new(Chat::new(turns()))).batch_deliveries()
        } else {
            Service::new(Arc::new(Chat::new(turns())))
        };
        let agent = Agent::new(provider.clone(), Arc::new(policy));
        let (b, c, _service) = tokio::join!(
            main.request(reservation.id(), text("b"), Duration::from_secs(3)),
            main.request(reservation.id(), text("c"), Duration::from_secs(3)),
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                harness.spawn(agent).inbox(&reservation).execute().await.unwrap()
            },
        );
        let replies = [b.unwrap().text(), c.unwrap().text()];
        assert_eq!(provider.calls(), calls, "batch: {batch}");
        if batch {
            assert_eq!(replies, ["one", "one"], "both requests get the turn's reply");
            let texts: Vec<String> =
                provider.requests()[0].messages.iter().map(|m| m.text()).collect();
            assert_eq!(texts, ["a", "b", "c"]);
        } else {
            assert_eq!(replies, ["two", "three"]);
        }
        harness.shutdown().await;
    }
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}

/// Turns that continue up to `max` cut-off replies in a row, or fail at the first if `max` is 0.
fn continuing(max: u32) -> Turns {
    let on_max_tokens = match NonZeroU32::new(max) {
        Some(in_a_row) => OnMaxTokens::Continue { in_a_row, prompt: CONTINUE_PROMPT.into() },
        None => OnMaxTokens::Fail,
    };
    Turns { on_max_tokens, ..turns() }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_answers_each_delivery_with_its_inner_policy() {
    let provider =
        Arc::new(ScriptedProvider::new([Step::text("three"), Step::text("3"), Step::text("4")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let inner = StructuredOutput::<u32>::new(turns(), NonZeroU32::new(3).unwrap());
    let agent = Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(inner))));
    let service = harness.spawn(agent).execute().await.unwrap();
    let first = main.request(service.id(), text("how many?"), Duration::from_secs(3)).await;
    assert_eq!(first.unwrap().text(), "3", "the inner policy asked again until it could parse");
    let second = main.request(service.id(), text("and now?"), Duration::from_secs(3)).await;
    assert_eq!(second.unwrap().text(), "4");
    assert_eq!(provider.calls(), 3);
    harness.shutdown().await;
}

/// Fails the first model call through it as a spent token budget would.
#[derive(Default)]
struct SpentOnce(AtomicBool);

#[async_trait]
impl Middleware<ModelCall> for SpentOnce {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        if !self.0.swap(true, Ordering::AcqRel) {
            return Err(Error::BudgetExceeded { limit: Limit::Tokens, max: 100, spent: 120 });
        }
        next.run(req).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_requester_tells_budget_interrupt_and_cancel_apart() {
    let started = Arc::new(Notify::new());
    let hang = |started: Arc<Notify>| {
        Step::text("never").after(async move {
            started.notify_one();
            std::future::pending().await
        })
    };
    let provider = Arc::new(ScriptedProvider::new([hang(started.clone()), hang(started.clone())]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns())))))
        .layer_model(Arc::new(SpentOnce::default()));
    let service = harness.spawn(agent).execute().await.unwrap();
    let to = service.id();

    let spent = main.request(to, text("one"), Duration::from_secs(3)).await;
    assert!(
        matches!(&spent, Err(Error::ErrorReply(e)) if matches!(**e, Error::BudgetExceeded { limit: Limit::Tokens, .. })),
        "{spent:?}"
    );

    let interrupt = async {
        started.notified().await;
        service.interrupt(None);
    };
    let (interrupted, ()) =
        tokio::join!(main.request(to, text("two"), Duration::from_secs(3)), interrupt);
    assert!(
        matches!(&interrupted, Err(Error::ErrorReply(e)) if matches!(**e, Error::Interrupted)),
        "{interrupted:?}"
    );

    let cancel = async {
        started.notified().await;
        service.cancel();
    };
    let (cancelled, ()) =
        tokio::join!(main.request(to, text("three"), Duration::from_secs(3)), cancel);
    assert!(matches!(cancelled, Err(Error::NoReply(id)) if id == to), "{cancelled:?}");
    assert!(matches!(service.join().await, Err(Error::Cancelled)));
    harness.shutdown().await;
}

fn service(provider: &Arc<ScriptedProvider>) -> Agent {
    Agent::new(provider.clone(), Arc::new(Service::new(Arc::new(Chat::new(turns())))))
}

/// A provider whose first call never finishes.
fn stalls() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new([Step::text("never").stall_after(0)]))
}

/// Waits until `events` has seen a model call start.
async fn model_call_started(events: &mut harness_core::Events) {
    while !matches!(&*events.recv().await.unwrap(), Event::ModelCallStarted(_)) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_service_does_not_serve_a_restored_request() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let id = harness.spawn(service(&stalls())).execute().await.unwrap().id();
    let main = harness.endpoint();
    let stop = async {
        model_call_started(&mut events).await;
        harness.shutdown().await;
    };
    let (reply, ()) = tokio::join!(main.request(id, text("q"), Duration::MAX), stop);
    assert!(matches!(reply, Err(Error::NoReply(_))), "{reply:?}");

    let harness = Harness::builder(journal).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let resumed = harness.resume(id, service(&provider)).execute().await.unwrap();
    let retry = harness.endpoint().request(id, text("q"), Duration::MAX).await.unwrap();
    assert_eq!(retry.text(), "answer");
    assert_eq!(provider.calls(), 1, "the restored request was not served");
    resumed.close_inbox();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_service_skips_a_restored_request_that_had_failed() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let main = harness.endpoint();
    let provider = Arc::new(ScriptedProvider::new([rate_limited()]));
    let first = harness.spawn(service(&provider)).execute().await.unwrap();
    let reply = main.request(first.id(), text("q"), Duration::MAX).await;
    assert!(matches!(reply, Err(Error::ErrorReply(_))), "{reply:?}");
    first.close_inbox();
    first.join().await.unwrap();

    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let resumed = harness.resume(first.id(), service(&provider)).execute().await.unwrap();
    let reply = main.request(resumed.id(), text("q2"), Duration::MAX).await.unwrap();
    assert_eq!(reply.text(), "answer");
    assert_eq!(provider.calls(), 1);
    let texts: Vec<String> = provider.requests()[0].messages.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["q", "q2"], "the skipped request stays in the history");
    resumed.close_inbox();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_service_serves_a_restored_seed() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let id = harness.spawn(service(&stalls())).prompt("first").execute().await.unwrap().id();
    model_call_started(&mut events).await;
    harness.shutdown().await;

    let harness = Harness::builder(journal).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("seed answer")]));
    let resumed = harness.resume(id, service(&provider)).execute().await.unwrap();
    resumed.close_inbox();
    assert_eq!(resumed.join().await.unwrap().text(), "seed answer");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_records_when_each_serve_begins_and_ends() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let main = harness.endpoint();
    let provider =
        Arc::new(ScriptedProvider::new([Step::text("first answer"), Step::text("second answer")]));
    let agent = Agent::new(
        provider.clone(),
        Arc::new(Service::new(Arc::new(Chat::new(turns()))).batch_deliveries()),
    );
    let reservation = harness.reserve_inbox();
    let id = reservation.id();
    let sent = main.send(id, text("a send")).unwrap();
    let spawn = async {
        tokio::task::yield_now().await;
        harness.spawn(agent).inbox(&reservation).execute().await.unwrap()
    };
    let (reply, handle) = tokio::join!(main.request(id, text("a request"), Duration::MAX), spawn);
    assert_eq!(reply.unwrap().text(), "first answer");
    let reply = main.request(id, text("another request"), Duration::MAX).await.unwrap();
    assert_eq!(reply.text(), "second answer");
    handle.close_inbox();
    handle.join().await.unwrap();

    let events = journal.events_of(id);
    let mut named: Vec<Vec<DeliveryId>> = Vec::new();
    let order: Vec<String> = events
        .iter()
        .filter_map(|e| match &**e {
            Event::Custom(custom) => Some(match custom.parse::<Serving>() {
                Some(serving) => {
                    let serving = serving.unwrap();
                    named.push(serving.deliveries);
                    format!("serving, requests only: {}", serving.requests_only)
                }
                None => {
                    let served = custom.parse::<Served>().unwrap().unwrap();
                    let stop = Some(StopReason::EndTurn);
                    assert_eq!(served.end, ServeEnd::Answered { stop });
                    assert_eq!(Some(&served.deliveries), named.last(), "it names the same");
                    "served".into()
                }
            }),
            Event::MessageAppended(m) if m.message.role == Role::User => Some(m.message.text()),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [
            "serving, requests only: false",
            "a send",
            "a request",
            "served",
            "serving, requests only: true",
            "another request",
            "served",
        ]
    );
    assert_eq!(named.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1]);
    assert_eq!(named[0][0], sent, "a sender finds what it sent by the id it was given");
    harness.shutdown().await;
}

/// Content no user message may hold: what an agent forwards when it sends its own reply on.
fn unappendable() -> Content {
    vec![Block::ToolUse(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({}) })]
}

const GUARD: Duration = Duration::from_secs(10);

#[tokio::test]
async fn a_delivery_that_cannot_be_appended_does_not_end_the_service() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness.spawn(service(&provider)).execute().await.unwrap();
    let me = harness.endpoint();
    let refused = me.request(handle.id(), unappendable(), GUARD).await.unwrap_err();
    let next = me.request(handle.id(), text("hello"), GUARD).await;
    handle.close_inbox();
    let ended = tokio::time::timeout(GUARD, handle.join()).await.unwrap();
    harness.shutdown().await;
    assert!(next.is_ok(), "first: {refused:?}; next: {next:?}; service: {ended:?}");
    assert!(!matches!(refused, Error::NoReply(_)), "{refused:?}");
}

#[tokio::test]
async fn a_serve_whose_delivery_cannot_be_appended_is_reported_as_ended() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness.spawn(service(&provider)).execute().await.unwrap();
    let _ = harness.endpoint().request(handle.id(), unappendable(), GUARD).await;
    handle.close_inbox();
    let _ = tokio::time::timeout(GUARD, handle.join()).await.unwrap();
    harness.shutdown().await;
    let records = journal.records();
    let serving = |r: &&Record| r.custom::<Serving>().is_some();
    let served = |r: &&Record| r.custom::<Served>().is_some();
    assert_eq!(records.iter().filter(serving).count(), 1);
    assert_eq!(records.iter().filter(served).count(), 1);
}

#[tokio::test]
async fn a_batch_is_served_without_the_delivery_that_cannot_be_appended() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("both")]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let inbox = harness.reserve_inbox();
    let main = harness.endpoint();
    let contents = [text("a"), unappendable(), text("c")];
    let sent = contents.map(|content| main.send(inbox.id(), content).unwrap());
    let policy = Service::new(Arc::new(Chat::new(turns()))).batch_deliveries();
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let handle = harness.spawn(agent).inbox(&inbox).execute().await.unwrap();
    handle.close_inbox();
    assert_eq!(handle.join().await.unwrap().text(), "both");
    harness.shutdown().await;

    let asked: Vec<String> = provider.requests()[0].messages.iter().map(|m| m.text()).collect();
    assert_eq!(asked, ["a", "c"]);
    let served: Vec<Served> = journal.records().iter().filter_map(|r| r.custom()?.ok()).collect();
    let [refused, answered] = &served[..] else { panic!("{served:?}") };
    assert_eq!(refused.deliveries, [sent[1]]);
    assert!(matches!(refused.end, ServeEnd::Failed { .. }), "{refused:?}");
    assert_eq!(answered.deliveries, [sent[0], sent[2]]);
    assert!(matches!(answered.end, ServeEnd::Answered { .. }), "{answered:?}");
}
