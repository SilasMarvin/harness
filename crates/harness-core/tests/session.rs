//! Session invariants: every tool use in the history gets answered, the history stays valid
//! provider input, and agents emit only their own telemetry.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::MessageAppended;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::ObserverLagged;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::TextDelta;
use harness_core::ToolUse;
use harness_core::project;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::json;

/// Steps once and returns the reply.
struct StepOnce;

#[async_trait]
impl Policy for StepOnce {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.step(request).await?.message)
    }
}

/// Runs `agent` under a journal and returns its result and journaled history.
async fn run(agent: Agent) -> (Result<Arc<Message>>, Vec<Arc<Message>>) {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    let result = handle.join().await;
    harness.shutdown().await;
    let history = project(journal.records().into_iter().filter(|r| r.event.agent() == Some(id)));
    (result, history)
}

#[tokio::test(flavor = "multi_thread")]
async fn step_dispatches_tool_uses_whatever_the_stop_reason() {
    for stop in [StopReason::EndTurn, StopReason::MaxTokens, StopReason::Other("x".into())] {
        let provider = ScriptedProvider::new(vec![
            Step::tool_call("c1", "echo", json!({"text": "hi"})).stop(stop.clone()),
        ]);
        let agent = Agent::new(provider, Arc::new(StepOnce)).tool(Arc::new(EchoTool));
        let (result, history) = run(agent).await;
        assert_eq!(result.unwrap().tool_uses().len(), 1, "{stop}");
        assert_eq!(history.last().unwrap().role, Role::Tool, "{stop}");
        check_tool_pairing(&history).unwrap_or_else(|e| panic!("{stop}: {e}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_uses_added_by_middleware_are_dispatched() {
    struct AddToolUse;
    #[async_trait]
    impl Middleware<ModelCall> for AddToolUse {
        async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
            let mut outcome = next.run(req).await?;
            let mut message = (*outcome.message).clone();
            let tool_use = ToolUse { id: "added".into(), name: "echo".into(), input: json!({}) };
            message.content.push(Box::new(tool_use));
            outcome.message = Arc::new(message);
            Ok(outcome)
        }
    }

    let provider = ScriptedProvider::new(vec![Step::text("plain")]);
    let agent = Agent::new(provider, Arc::new(StepOnce))
        .tool(Arc::new(EchoTool))
        .layer_model(Arc::new(AddToolUse));
    let (result, history) = run(agent).await;
    assert_eq!(result.unwrap().tool_uses()[0].id, "added");
    check_tool_pairing(&history).unwrap();
    assert_eq!(history.last().unwrap().role, Role::Tool);
}

#[tokio::test(flavor = "multi_thread")]
async fn call_and_push_refuse_to_run_past_unanswered_tool_uses() {
    /// Calls the model twice without dispatching in between.
    struct CallTwice;
    #[async_trait]
    impl Policy for CallTwice {
        async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
            let request = session.build_request().await?;
            session.call(request).await?;
            let pushed = session.push(Message::user("more")).await;
            assert!(matches!(pushed, Err(Error::UnansweredToolUses(_))), "{pushed:?}");
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
    }

    let provider = ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", json!({"text": "hi"})),
        Step::text("never"),
    ]);
    let agent = Agent::new(provider.clone(), Arc::new(CallTwice)).tool(Arc::new(EchoTool));
    let (result, history) = run(agent).await;
    match result {
        Err(Error::UnansweredToolUses(ids)) => assert_eq!(ids, vec!["c1".to_string()]),
        other => panic!("expected UnansweredToolUses, got {other:?}"),
    }
    assert_eq!(provider.calls(), 1, "the second call never reaches the provider");
    assert_eq!(history.len(), 2, "nothing is appended after the unanswered tool use");
}

#[tokio::test(flavor = "multi_thread")]
async fn emit_accepts_own_telemetry_and_rejects_durable_or_foreign_events() {
    let harness = Harness::builder().build();
    let mut events = harness.subscribe();
    let cx = Cx::for_test(&harness);
    let me = cx.agent_id();

    cx.emit(TextDelta { agent: me, call: 1, text: "hi".into() }).unwrap();
    let received = events.recv().await.unwrap();
    assert!(received.as_any().downcast_ref::<TextDelta>().is_some());

    let durable = cx.emit(MessageAppended {
        agent: me,
        message: Arc::new(Message::user("x")),
        usage: None,
        stop: None,
    });
    assert!(matches!(durable, Err(Error::InvalidEvent(_))), "{durable:?}");
    let foreign = cx.emit(TextDelta { agent: AgentId::new(), call: 1, text: "hi".into() });
    assert!(matches!(foreign, Err(Error::InvalidEvent(_))), "{foreign:?}");
    let runtime_wide = cx.emit(ObserverLagged { dropped: 1 });
    assert!(matches!(runtime_wide, Err(Error::InvalidEvent(_))), "{runtime_wide:?}");
    assert!(events.try_recv().is_err(), "rejected events are not emitted");
    harness.shutdown().await;
}

/// Calls the model until a call succeeds, reporting the turn counter after each attempt.
struct CallUntilOk;

#[async_trait]
impl Policy for CallUntilOk {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let mut turns = Vec::new();
        loop {
            let request = session.build_request().await?;
            let result = session.call(request).await;
            turns.push(session.cx().turn().to_string());
            if let Ok(outcome) = result {
                assert!(outcome.tool_uses().is_empty());
                return Ok(Arc::new(Message::assistant(turns.join(","))));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_call_counts_no_turn_and_reports_the_turn_it_attempted() {
    let provider = ScriptedProvider::new(vec![Step::error("boom"), Step::text("ok")]);
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(CallUntilOk));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "0,1");
    let events = harness_testing::drain_bus(rx, 1, std::time::Duration::from_secs(3)).await;
    let started: Vec<u32> = events
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<harness_core::ModelCallStarted>())
        .filter_map(|t| t.turn)
        .collect();
    assert_eq!(started, [1, 1], "the failed call and the retry both attempt turn 1");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_is_journaled_with_the_reply_and_reported_with_tool_io() {
    let usage = harness_core::Usage { input_tokens: 7, output_tokens: 3, ..Default::default() };
    let provider = ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", json!({"text": "hi"})).usage(usage),
        Step::text("done"),
    ]);
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(StepOnce)).tool(Arc::new(EchoTool));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = harness_testing::drain_bus(rx, 1, std::time::Duration::from_secs(3)).await;

    let appended: Vec<Option<harness_core::Usage>> = journal
        .events_of(handle.id())
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<MessageAppended>())
        .map(|m| m.usage)
        .collect();
    assert_eq!(appended, [None, Some(usage), None], "prompt, reply, tool results");

    let find = |kind: &str| events.iter().find(|e| harness_core::event_type(e.as_ref()) == kind);
    let completed = find("model_call_completed").unwrap();
    let completed = completed.as_any().downcast_ref::<harness_core::ModelCallCompleted>().unwrap();
    assert_eq!((completed.turn, completed.usage), (Some(1), usage));
    let requested = find("tool_call_requested").unwrap();
    let requested = requested.as_any().downcast_ref::<harness_core::ToolCallRequested>().unwrap();
    assert_eq!(requested.input, json!({"text": "hi"}));
    let done = find("tool_call_completed").unwrap();
    let done = done.as_any().downcast_ref::<harness_core::ToolCallCompleted>().unwrap();
    assert_eq!(
        (harness_core::render_text(&done.content), done.is_error),
        ("echoed: hi".into(), false)
    );
    harness.shutdown().await;
}

/// Samples twice without appending, then keeps the second sample.
struct SampleTwice;

#[async_trait]
impl Policy for SampleTwice {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let first = session.sample(request).await?;
        let request = session.build_request().await?;
        let second = session.sample(request).await?;
        assert_eq!(session.history().len(), 1, "samples are not appended");
        assert_eq!(session.cx().turn(), 0, "samples complete no turn");
        assert_ne!(first.message.text(), second.message.text());
        session.push(Message::clone(&second.message)).await?;
        assert_eq!(session.cx().turn(), 1, "a pushed assistant message completes a turn");
        Ok(second.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sample_calls_the_model_without_appending() {
    let usage = harness_core::Usage { input_tokens: 2, output_tokens: 1, ..Default::default() };
    let provider = ScriptedProvider::new(vec![Step::text("a").usage(usage), Step::text("b")]);
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(SampleTwice));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "b");
    let events = harness_testing::drain_bus(rx, 1, std::time::Duration::from_secs(3)).await;
    let samples: Vec<harness_core::Usage> = events
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<harness_core::ModelCallCompleted>())
        .map(|s| s.usage)
        .collect();
    assert_eq!(samples, [usage, harness_core::Usage::default()]);
    let started =
        events.iter().filter_map(|e| e.as_any().downcast_ref::<harness_core::ModelCallStarted>());
    assert!(started.into_iter().all(|s| s.turn.is_none()), "samples attempt no turn");
    harness.shutdown().await;
}

/// Makes each call's first attempt against a provider that fails, then lets the call through.
struct FailFirstAttempt;

#[async_trait]
impl Middleware<ModelCall> for FailFirstAttempt {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let failing = ScriptedProvider::new(vec![Step::error("transient")]);
        let first = next.clone().run(ModelCallReq { provider: failing, ..req.clone() }).await;
        assert!(first.is_err());
        next.run(req).await
    }
}

/// Samples twice concurrently and commits the first.
struct TwoSamples;

#[async_trait]
impl Policy for TwoSamples {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let (a, b) = tokio::join!(session.sample(request.clone()), session.sample(request));
        let (a, _b) = (a?, b?);
        session.commit(&a).await?;
        Ok(a.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_samples_number_their_attempts_separately_and_commit_keeps_usage() {
    let usage = harness_core::Usage { input_tokens: 4, output_tokens: 2, ..Default::default() };
    let provider =
        ScriptedProvider::new(vec![Step::text("a").usage(usage), Step::text("b").usage(usage)]);
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let rx = harness.subscribe();
    let agent = Agent::new(provider, Arc::new(TwoSamples)).layer_model(Arc::new(FailFirstAttempt));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = harness_testing::drain_bus(rx, 1, std::time::Duration::from_secs(3)).await;

    let mut attempts: Vec<(u64, u32)> = events
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<harness_core::ModelAttempt>())
        .map(|a| (a.call, a.attempt))
        .collect();
    attempts.sort();
    assert_eq!(attempts, [(1, 1), (1, 2), (2, 1), (2, 2)]);
    let failed = events.iter().filter(|e| e.as_any().is::<harness_core::ModelAttemptFailed>());
    assert_eq!(failed.count(), 2);

    let appended: Vec<Option<harness_core::Usage>> = journal
        .events_of(handle.id())
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<MessageAppended>())
        .map(|m| m.usage)
        .collect();
    assert_eq!(appended, [None, Some(usage)], "the committed sample keeps its usage");
    assert_eq!(handle.snapshot().turn, 1);
    harness.shutdown().await;
}

/// Waits forever without watching the cancel token.
struct Stuck;

#[async_trait]
impl Middleware<ModelCall> for Stuck {
    async fn handle(&self, _req: ModelCallReq, _next: Next<ModelCall>) -> Result<Outcome> {
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_ends_a_model_call_whatever_its_middleware_waits_on() {
    let harness = Harness::builder().build();
    let agent = Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(StepOnce))
        .layer_model(Arc::new(Stuck));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    handle.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), handle.join()).await;
    assert!(matches!(result, Ok(Err(Error::Cancelled))), "got: {result:?}");
    harness.shutdown().await;
}

/// A memory journal whose appends take 200 ms.
struct SlowJournal(Arc<MemoryJournal>);

#[async_trait]
impl harness_core::Journal for SlowJournal {
    async fn append(&self, events: &[Arc<dyn harness_core::Event>]) -> Result<()> {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        self.0.append(events).await
    }
    fn load(
        &self,
        agent: AgentId,
    ) -> futures::stream::BoxStream<'static, Result<harness_core::Record>> {
        self.0.load(agent)
    }
    fn agents(&self) -> futures::stream::BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

/// Abandons a push under a timeout, then pushes again.
struct AbandonPush;

#[async_trait]
impl Policy for AbandonPush {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let abandoned = std::time::Duration::from_millis(10);
        let first = tokio::time::timeout(abandoned, session.push(Message::user("a"))).await;
        assert!(first.is_err(), "the push is still journaling");
        session.push(Message::user("b")).await?;
        unreachable!("the second push must fail")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_append_dropped_mid_write_fails_every_later_append() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(Arc::new(SlowJournal(journal.clone()))).build();
    let agent = Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(AbandonPush));
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(&result, Err(Error::Journal(m)) if m.contains("dropped")), "{result:?}");
    harness.shutdown().await;
}

/// Signals that it was called, then never returns.
struct Hang(Arc<tokio::sync::Notify>);

#[async_trait]
impl harness_core::DynTool for Hang {
    fn name(&self) -> &str {
        "hang"
    }
    fn description(&self) -> &str {
        "Never return."
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn call(
        &self,
        _input: serde_json::Value,
        _cx: Cx,
    ) -> Result<harness_core::ToolValue, harness_core::ToolError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

/// Answers the tool uses `e`, `p` and `h` of one reply three ways: `p` with `push` first, then `e`
/// by `dispatch`, and `h`, which hangs until the agent is cancelled, with the result the cancel
/// writes. Checks `tool_results` along the way.
struct AnswerThreeWays;

#[async_trait]
impl Policy for AnswerThreeWays {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let results = |session: &Session, outcome: &Outcome| -> Vec<(String, String, bool)> {
            let results = session.tool_results(outcome).into_iter();
            results
                .map(|r| (r.id.clone(), harness_core::render_text(&r.content), r.is_error))
                .collect()
        };
        let request = session.build_request().await?;
        let sampled = session.sample(request.clone()).await?;
        let outcome = session.call(request).await?;
        assert!(results(&session, &sampled).is_empty(), "a sample is not in the history");
        assert!(results(&session, &outcome).is_empty(), "nothing is answered yet");

        let pushed = harness_core::ToolResult {
            id: "p".into(),
            content: harness_core::text_content("pushed"),
            is_error: false,
        };
        session.push(Message::tool_results(vec![Box::new(pushed)])).await?;
        assert_eq!(results(&session, &outcome), [("p".into(), "pushed".into(), false)]);

        assert!(matches!(session.dispatch().await, Err(Error::Cancelled)));
        assert_eq!(
            results(&session, &outcome),
            [
                ("e".into(), "echoed: hi".into(), false),
                ("p".into(), "pushed".into(), false),
                ("h".into(), "cancelled".into(), true),
            ],
            "in tool-use order, not the order they were appended"
        );
        Ok(outcome.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_results_answer_a_reply_in_tool_use_order_however_each_was_added() {
    let uses = || {
        Step::tool_calls(vec![
            ("e", "echo", json!({"text": "hi"})),
            ("p", "echo", json!({"text": "unused"})),
            ("h", "hang", json!({})),
        ])
    };
    let provider = ScriptedProvider::new(vec![uses(), uses()]);
    let one_at_a_time = harness_core::RuntimeConfig {
        max_tool_concurrency: std::num::NonZeroUsize::MIN,
        ..Default::default()
    };
    let harness = Harness::builder().config(one_at_a_time).build();
    let entered = Arc::new(tokio::sync::Notify::new());
    let agent = Agent::new(provider, Arc::new(AnswerThreeWays))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(Hang(entered.clone())));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let timeout = std::time::Duration::from_secs(3);
    tokio::time::timeout(timeout, entered.notified()).await.expect("`h` runs after `e`");
    handle.cancel();
    tokio::time::timeout(timeout, handle.join()).await.unwrap().unwrap();
    harness.shutdown().await;
}

/// Reports how many messages the agent was restored with, and the length of its history.
struct ReportRestored;

#[async_trait]
impl Policy for ReportRestored {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let report = format!("{} of {}", session.restored(), session.history().len());
        Ok(Arc::new(Message::assistant(report)))
    }
}

/// Calls the model once and leaves its tool uses unanswered.
struct CallOnce;

#[async_trait]
impl Policy for CallOnce {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.call(request).await?.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_counts_the_journaled_history_and_its_repair_but_not_new_input() {
    let harness = Harness::builder().journal(MemoryJournal::new()).build();
    let report = || Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(ReportRestored));
    let fresh = harness.spawn(report().instructions("be brief")).prompt("go").execute().await;
    assert_eq!(fresh.unwrap().join().await.unwrap().text(), "0 of 2");

    let provider = ScriptedProvider::new(vec![Step::tool_call("c1", "echo", json!({}))]);
    let agent = Agent::new(provider, Arc::new(CallOnce)).instructions("be brief");
    let mut first = harness.spawn(agent).prompt("go").execute().await.unwrap();
    first.join().await.unwrap();
    let id = first.id();

    let mut repaired = harness.spawn(report()).resume_from(id).execute().await.unwrap();
    let text = repaired.join().await.unwrap().text();
    assert_eq!(text, "4 of 4", "instructions, prompt, reply, and the repair answering its call");
    let mut prompted =
        harness.spawn(report()).resume_from(id).prompt("again").execute().await.unwrap();
    assert_eq!(prompted.join().await.unwrap().text(), "4 of 5", "the prompt is new input");
    harness.shutdown().await;
}
