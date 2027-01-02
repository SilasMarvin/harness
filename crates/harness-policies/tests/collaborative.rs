use std::borrow::Cow;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolChoice;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_core::ToolValue;
use harness_core::text_content;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Collaborative;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

/// Closes the inbox of the agent that calls it.
struct CloseOwnInbox;

#[async_trait]
impl DynTool for CloseOwnInbox {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "close_own_inbox".into(),
            description: "Close the calling agent's inbox.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        cx.close_inbox(cx.agent_id())?;
        Ok(ToolValue::text("inbox closed"))
    }
}

#[tokio::test]
async fn a_closed_inbox_with_no_input_ends_without_calling_the_model() {
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let reservation = harness.reserve_inbox();
    harness.endpoint().close_inbox(reservation.id()).unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
        .instructions("be brief");
    let handle = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish once its inbox is closed")
        .expect("a closed inbox must end the policy without calling the model");
    assert_eq!(msg.text(), "");
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn closed_while_working_with_nothing_queued_it_ends_at_the_next_drain() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "close_own_inbox", json!({})),
        Step::tool_use("c2", "close_own_inbox", json!({})),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let reservation = harness.reserve_inbox();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
        .tool(Arc::new(CloseOwnInbox));
    let handle = harness.spawn(agent).prompt("go").inbox(&reservation).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("a closed Collaborative must end")
        .unwrap();
    assert_eq!(msg.tool_uses()[0].id, "c1");
    assert_eq!(provider.calls(), 1, "the model's next call is not made");
    harness.shutdown().await;
}

#[tokio::test]
async fn queued_delivery_is_folded_into_history_on_current_thread_runtime() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "close_own_inbox", json!({})),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    main.send(reservation.id(), vec![Block::text("from peer")]).unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
        .tool(Arc::new(CloseOwnInbox));
    let handle = harness.spawn(agent).prompt("go").inbox(&reservation).execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("Collaborative must finish its turn")
        .unwrap();
    let request = &provider.requests()[0];
    let texts: Vec<String> = request.messages.iter().map(|m| m.text()).collect();
    assert_eq!(texts, vec!["go", "from peer"]);
    harness.shutdown().await;
}

/// Waits for `release` after signalling `entered`.
struct Gate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl DynTool for Gate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gate".into(),
            description: "Wait until released.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolValue::text("released"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_while_working_it_answers_what_was_queued_then_ends() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "gate", json!({})),
        Step::tool_use("c2", "close_own_inbox", json!({})),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = Gate { entered: entered.clone(), release: release.clone() };
    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
        .tool(Arc::new(gate))
        .tool(Arc::new(CloseOwnInbox));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), entered.notified()).await.unwrap();
    main.send(handle.id(), vec![Block::text("from peer")]).unwrap();
    handle.close_inbox();
    release.notify_one();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.tool_uses()[0].id, "c2", "it ends after the turn that saw the delivery");
    assert_eq!(provider.calls(), 2);
    let last_input = provider.requests()[1].messages.last().unwrap().text();
    assert_eq!(last_input, "from peer", "the delivery queued before the close is answered");
    harness.shutdown().await;
}

#[tokio::test]
async fn closed_while_waiting_it_answers_what_was_queued_then_ends() {
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::tool_use("c1", "close_own_inbox", json!({}))]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    main.send(reservation.id(), vec![Block::text("from peer")]).unwrap();
    main.close_inbox(reservation.id()).unwrap();

    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
        .instructions("be brief")
        .tool(Arc::new(CloseOwnInbox));
    let handle = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();

    tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(provider.calls(), 1);
    let last_input = provider.requests()[0].messages.last().unwrap().text();
    assert_eq!(last_input, "from peer");
    harness.shutdown().await;
}

/// Fails unless its input has `"ok": true`.
struct Submit;

#[async_trait]
impl DynTool for Submit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "submit".into(),
            description: "Submit the answer.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        if input["ok"] == json!(true) {
            Ok(ToolValue::text("accepted"))
        } else {
            Err(ToolError::message("rejected"))
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finish_on_tool_waits_for_a_call_that_succeeds() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "submit", json!({"ok": false})),
        Step::tool_use("c2", "submit", json!({"ok": true})),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(
        provider.clone(),
        Arc::new(Collaborative::new(turns()).finish_on_tool("submit")),
    )
    .tool(Arc::new(Submit));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(provider.calls(), 2, "the rejected submit is shown to the model, which retries");
    harness.shutdown().await;
}

struct GatedSibling {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl DynTool for GatedSibling {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "sibling".into(),
            description: "Finish after the terminal result is appended.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolValue::text("sibling result"))
    }
}

struct ReleaseSibling(Arc<tokio::sync::Notify>);

impl Drop for ReleaseSibling {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn terminal_first_batch(terminal_ok: bool, prior_success: bool) {
    let mut script = vec![Step::tool_uses(vec![
        ("terminal", "submit", json!({"ok":terminal_ok})),
        ("sibling", "sibling", json!({})),
    ])];
    if !terminal_ok {
        script.push(Step::text("continued"));
    }
    let provider = Arc::new(ScriptedProvider::new(script));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let _release = ReleaseSibling(release.clone());
    let agent = Agent::new(
        provider.clone(),
        Arc::new(
            Collaborative::new(Turns {
                on_refused: OnRefused::Fail,
                max_tool_concurrency: NonZeroUsize::new(2).unwrap(),
                ..turns()
            })
            .finish_on_tool("submit"),
        ),
    )
    .tool(Arc::new(Submit))
    .tool(Arc::new(GatedSibling { entered: entered.clone(), release: release.clone() }));
    let mut seed = vec![Arc::new(Message::user("go"))];
    if prior_success {
        seed.extend([
            Arc::new(Message::new(
                harness_core::Role::Assistant,
                vec![harness_core::Block::ToolUse(harness_core::ToolUse {
                    id: "prior-terminal".into(),
                    name: "submit".into(),
                    input: json!({"ok":true}),
                })],
            )),
            Arc::new(Message::tool_results(vec![harness_core::ToolResult {
                id: "prior-terminal".into(),
                content: harness_core::text_content("accepted"),
                is_error: false,
                error_kind: None,
            }])),
            Arc::new(Message::user("another turn")),
        ]);
    }
    let handle = harness.spawn(agent).seed(seed).execute().await.unwrap();
    let started = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.is_ok();
    let terminal_finished = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if let Event::ToolCallCompleted(done) = event.as_ref()
                && done.tool_use == "terminal"
            {
                break;
            }
        }
    })
    .await
    .is_ok();
    release.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(2), handle.join()).await;
    harness.shutdown().await;
    assert!(started && terminal_finished, "terminal must finish before the held sibling");
    let answer = finished.unwrap().unwrap();
    assert_eq!(provider.calls(), if terminal_ok { 1 } else { 2 });
    let snapshot = handle.snapshot();
    let requests = provider.requests();
    harness_testing::check_tool_pairing(&snapshot.history).unwrap();
    let batch = if terminal_ok {
        assert_eq!(answer.tool_uses().len(), 2);
        &snapshot.history
    } else {
        assert_eq!(answer.text(), "continued");
        &requests[1].messages
    };
    let last = batch.last().unwrap();
    assert_eq!(last.role, harness_core::Role::Tool);
    let last_result = last.content[0].as_tool_result().unwrap();
    assert_eq!(last_result.id, "sibling", "terminal success cannot depend on history.last");
}

#[tokio::test]
async fn terminal_success_finishing_first_ends_without_an_extra_model_call() {
    terminal_first_batch(true, false).await;
}

#[tokio::test]
async fn terminal_failure_finishing_first_continues_after_a_successful_sibling() {
    terminal_first_batch(false, false).await;
}

#[tokio::test]
async fn prior_turn_terminal_success_does_not_end_a_current_failed_terminal_turn() {
    terminal_first_batch(false, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_with_no_history_waits_for_a_delivery() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("got it")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())));
    let handle = harness.spawn(agent).execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.calls(), 0, "nothing to answer yet");
    main.send(handle.id(), vec![Block::text("task")]).unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "got it");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn collaborative_with_only_instructions_waits_for_a_delivery() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("got it")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
        .instructions("be brief");
    let handle = harness.spawn(agent).execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(provider.calls(), 0, "instructions alone ask for nothing");
    main.send(handle.id(), vec![Block::text("task")]).unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "got it");
    let roles: Vec<Role> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::System, Role::User]);
    harness.shutdown().await;
}

#[tokio::test]
async fn deliveries_become_the_messages_the_delivery_hook_builds() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("heard")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    main.send(reservation.id(), harness_core::text_content("hi")).unwrap();

    let policy = Collaborative::new(turns())
        .delivery_message(|d| Message::user(format!("{}: {}", d.from(), d.text())).with_id("m1"));
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let handle = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap().unwrap();
    assert_eq!(msg.text(), "heard");
    let user = &provider.requests()[0].messages[0];
    assert_eq!((user.role, user.text()), (Role::User, format!("{}: hi", main.id())));
    assert_eq!(user.id.as_deref(), Some("m1"));
    harness.shutdown().await;
}

#[tokio::test]
async fn requests_keep_the_tool_choice_the_agent_sets() {
    for (choice, required) in [(ToolChoice::Auto, false), (ToolChoice::Required, true)] {
        let provider = Arc::new(ScriptedProvider::new(vec![Step::text("done")]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())))
            .params(ModelParams::new().tool_choice(choice));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "done");
        let sent = &provider.requests()[0].params.tool_choice;
        assert_eq!(matches!(sent, ToolChoice::Required), required, "{sent:?}");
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

#[tokio::test]
async fn a_delivery_that_cannot_be_appended_fails_alone() {
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(provider.clone(), Arc::new(Collaborative::new(turns())));
    let handle = harness.spawn(agent).execute().await.unwrap();
    let main = harness.endpoint();
    let input = json!({});
    let call = Block::ToolUse(ToolUse { id: "c1".into(), name: "echo".into(), input });
    let refused = main.request(handle.id(), vec![call], Duration::from_secs(10)).await.unwrap_err();
    assert!(matches!(refused, Error::ErrorReply { .. }), "{refused:?}");

    let sent = main.send(handle.id(), text_content("hello")).unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(10), handle.join()).await.unwrap();
    harness.shutdown().await;
    assert_eq!(answer.unwrap().text(), "answer");
    let served: Vec<Served> = journal.records().iter().filter_map(|r| r.custom()?.ok()).collect();
    let [refused, answered] = &served[..] else { panic!("{served:?}") };
    assert_eq!(refused.deliveries.len(), 1);
    assert!(matches!(refused.end, ServeEnd::Failed { .. }), "{refused:?}");
    assert_eq!(answered.deliveries, [sent]);
    assert!(matches!(answered.end, ServeEnd::Answered { .. }), "{answered:?}");
}

/// `Collaborative` with a delivery already queued when it starts.
struct Queued(Collaborative, Endpoint);

#[async_trait]
impl Policy for Queued {
    fn name(&self) -> Cow<'static, str> {
        self.0.name()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        self.1.send(session.cx().agent_id(), text_content("again"))?;
        self.0.run(session).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_queued_as_a_resumed_policy_starts_is_answered_however_the_last_reply_ended() {
    let short = |stop| vec![Step::text("short").stop(stop)];
    let capped = Turns { max_turns: NonZeroU32::new(1), ..turns() };
    let once = OnMaxTokens::Continue {
        in_a_row: NonZeroU32::new(1).unwrap(),
        prompt: CONTINUE_PROMPT.into(),
    };
    let continues = |turns| Turns { on_max_tokens: once.clone(), ..turns };
    let finish = Step::tool_use("f1", "echo", json!({"text": "done"}));
    let cut_off = StopReason::MaxTokens;
    let cases = [
        ("finished", turns(), short(StopReason::EndTurn)),
        ("finish tool", turns(), vec![finish]),
        ("refused", turns(), short(StopReason::Refusal)),
        ("cut off", turns(), short(cut_off.clone())),
        ("cut off again", continues(turns()), [short(cut_off.clone()), short(cut_off)].concat()),
        ("cut off at the cap", continues(capped.clone()), short(StopReason::MaxTokens)),
        ("paused at the cap", capped, short(StopReason::Pause)),
        ("context overflow", turns(), short(StopReason::ContextOverflow)),
        ("no tool use", turns(), short(StopReason::ToolUse)),
        ("unknown", turns(), short(StopReason::Other("odd".into()))),
    ];
    for (name, turns, replies) in cases {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let policy = || Collaborative::new(turns.clone()).finish_on_tool("echo");
        let provider = Arc::new(ScriptedProvider::new(replies));
        let agent = Agent::new(provider, Arc::new(policy())).tool(Arc::new(EchoTool));
        let first = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let left = first.join().await.is_ok();
        assert_eq!(left, name.starts_with("finish"), "{name}");

        let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
        let queued = Queued(policy(), harness.endpoint());
        let agent = Agent::new(provider.clone(), Arc::new(queued)).tool(Arc::new(EchoTool));
        let before = journal.records().len();
        let resumed = harness.resume(first.id(), agent).execute().await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(10), resumed.join()).await;
        assert_eq!(answer.expect(name).expect(name).text(), "answer", "{name}");
        let requests = provider.requests();
        assert_eq!(requests.len(), 1, "{name}");
        assert_eq!(requests[0].messages.last().unwrap().text(), "again", "{name}");
        harness.shutdown().await;
        let records = journal.records();
        let served = records[before..].iter().filter_map(|r| r.custom::<Served>());
        let served: Vec<Served> = served.map(|served| served.unwrap()).collect();
        let [served] = &served[..] else { panic!("{name}: {served:?}") };
        assert_eq!(served.deliveries.len(), 1, "{name}");
    }
}
