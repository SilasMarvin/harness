//! Session invariants: every tool use in the history gets answered, the history stays valid
//! provider input, and agents emit only their own telemetry.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use harness_testing::transcript;
use serde_json::json;

/// Steps once and returns the reply.
struct StepOnce;

#[async_trait]
impl Policy for StepOnce {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "StepOnce".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.step(request, NonZeroUsize::new(16).unwrap()).await?.message)
    }
}

/// Runs `agent` under a journal and returns its result and journaled history.
async fn run(agent: Agent) -> (Result<Arc<Message>>, Vec<Arc<Message>>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    let result = handle.join().await;
    harness.shutdown().await;
    let history = transcript(journal.records().into_iter().filter(|r| r.event.agent() == Some(id)));
    (result, history)
}

#[tokio::test(flavor = "multi_thread")]
async fn step_dispatches_tool_uses_whatever_the_stop_reason() {
    for stop in [StopReason::EndTurn, StopReason::MaxTokens, StopReason::Other("x".into())] {
        let provider = Arc::new(ScriptedProvider::new(vec![
            Step::tool_use("c1", "echo", json!({"text": "hi"})).stop(stop.clone()),
        ]));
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
            message.content.push(Block::ToolUse(tool_use));
            outcome.message = Arc::new(message);
            Ok(outcome)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("plain")]));
    let agent = Agent::new(provider, Arc::new(StepOnce))
        .tool(Arc::new(EchoTool))
        .layer_model(Arc::new(AddToolUse));
    let (result, history) = run(agent).await;
    assert_eq!(result.unwrap().tool_uses()[0].id, "added");
    check_tool_pairing(&history).unwrap();
    assert_eq!(history.last().unwrap().role, Role::Tool);
}

/// Shapes its request, steps, and returns the result answering the reply's tool use.
struct ShapedStep(fn(&mut harness_core::ModelRequest));

#[async_trait]
impl Policy for ShapedStep {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ShapedStep".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut request = session.build_request().await?;
        (self.0)(&mut request);
        session.step(request, NonZeroUsize::new(16).unwrap()).await?;
        Ok(session.history().last().unwrap().clone())
    }
}

/// After a step whose request offered only `noop`, pushes its own assistant message using `echo`
/// and dispatches it.
struct PushAfterNarrowed;

#[async_trait]
impl Policy for PushAfterNarrowed {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PushAfterNarrowed".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut request = session.build_request().await?;
        request.tools.retain(|t| t.name == "noop");
        session.step(request, NonZeroUsize::new(16).unwrap()).await?;
        session.push(echo_use("c2")).await?;
        session.dispatch(NonZeroUsize::new(16).unwrap()).await?;
        Ok(session.history().last().unwrap().clone())
    }
}

fn echo_use(id: &str) -> Message {
    let input = json!({"text": "x"});
    Message::new(
        Role::Assistant,
        vec![Block::ToolUse(ToolUse { id: id.into(), name: "echo".into(), input })],
    )
}

/// Removes every tool from the request it passes on.
struct DropTools;

#[async_trait]
impl Middleware<ModelCall> for DropTools {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        req.request.tools.clear();
        next.run(req).await
    }
}

/// The text of the tool result `message` holds, and whether it is an error.
fn answer(message: &Message) -> (String, bool) {
    let result = message.content[0].as_tool_result().unwrap();
    (harness_core::render_text(&result.content), result.is_error)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_request_binds_which_tool_uses_run() {
    use harness_core::ToolChoice;
    let echo = || Step::tool_use("c1", "echo", json!({"text": "x"}));
    let tools = |agent: Agent| agent.tool(Arc::new(EchoTool)).tool(Arc::new(Noop));
    let shaped = |shape| {
        tools(Agent::new(
            Arc::new(ScriptedProvider::new(vec![echo()])),
            Arc::new(ShapedStep(shape)),
        ))
    };
    let ran = ("echoed: x".to_string(), false);
    let refused =
        |(text, is_error): (String, bool)| is_error && text.starts_with("unknown tool: echo");

    let (result, _) = run(shaped(|_| {})).await;
    assert_eq!(answer(&result.unwrap()), ran, "every listed tool runs");
    let (result, _) = run(shaped(|r| r.tools.retain(|t| t.name == "noop"))).await;
    assert!(refused(answer(&result.unwrap())), "an unlisted tool does not run");
    let (result, _) = run(shaped(|r| r.params.tool_choice = ToolChoice::None)).await;
    assert!(refused(answer(&result.unwrap())), "no tool runs under ToolChoice::None");
    let named = |r: &mut harness_core::ModelRequest| {
        r.params.tool_choice = ToolChoice::Named("noop".into())
    };
    let (result, _) = run(shaped(named)).await;
    assert!(refused(answer(&result.unwrap())), "only the named tool runs");
    let named = |r: &mut harness_core::ModelRequest| {
        r.params.tool_choice = ToolChoice::Named("echo".into())
    };
    let (result, _) = run(shaped(named)).await;
    assert_eq!(answer(&result.unwrap()), ran, "the named tool runs");

    let pushed =
        Agent::new(Arc::new(ScriptedProvider::new(vec![echo()])), Arc::new(PushAfterNarrowed));
    let (result, _) = run(tools(pushed)).await;
    assert_eq!(answer(&result.unwrap()), ran, "a pushed message runs every tool");

    let advisory = shaped(|_| {}).layer_model(Arc::new(DropTools));
    let (result, _) = run(advisory).await;
    assert_eq!(answer(&result.unwrap()), ran, "middleware removing a tool does not bind");
}

/// A tool named `noop` that does nothing.
struct Noop;

#[async_trait]
impl harness_core::DynTool for Noop {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "noop".into(),
            description: "Does nothing.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(
        &self,
        _input: serde_json::Value,
        _cx: Cx,
    ) -> Result<harness_core::ToolValue, harness_core::ToolError> {
        Ok(harness_core::ToolValue::text(""))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn call_and_push_refuse_to_run_past_unanswered_tool_uses() {
    /// Calls the model twice without dispatching in between.
    struct CallTwice;
    #[async_trait]
    impl Policy for CallTwice {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "CallTwice".into()
        }

        async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
            let request = session.build_request().await?;
            session.call(request).await?;
            let pushed = session.push(Message::user("more")).await;
            assert!(matches!(pushed, Err(Error::UnansweredToolUses(_))), "{pushed:?}");
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "echo", json!({"text": "hi"})),
        Step::text("never"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(CallTwice)).tool(Arc::new(EchoTool));
    let (result, history) = run(agent).await;
    match result {
        Err(Error::UnansweredToolUses(ids)) => assert_eq!(ids, vec!["c1".to_string()]),
        other => panic!("expected UnansweredToolUses, got {other:?}"),
    }
    assert_eq!(provider.calls(), 1, "the second call never reaches the provider");
    assert_eq!(history.len(), 3, "the finish answers the tool use, and nothing else is appended");
    assert_eq!(history[2].role, Role::Tool);
}

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Progress {
    done: u32,
}

impl harness_core::event::CustomEvent for Progress {
    const KIND: &'static str = "session_test.progress";
}

#[tokio::test(flavor = "multi_thread")]
async fn emit_sends_the_agents_custom_event_as_telemetry() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let cx = Cx::for_test(&harness);

    cx.emit(&Progress { done: 3 }).unwrap();
    let received = events.recv().await.unwrap();
    let Event::Custom(custom) = received.as_ref() else { panic!("{:?}", received) };
    assert_eq!((custom.agent, custom.durable), (cx.agent_id(), false));
    assert_eq!(custom.parse::<Progress>().unwrap().unwrap(), Progress { done: 3 });
    assert!(!received.is_durable());
    harness.shutdown().await;
}

/// Calls the model until a call succeeds, reporting the turn counter after each attempt.
struct CallUntilOk;

#[async_trait]
impl Policy for CallUntilOk {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "CallUntilOk".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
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
    let provider = Arc::new(ScriptedProvider::new(vec![Step::error("boom"), Step::text("ok")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(provider, Arc::new(CallUntilOk));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "0,1");
    let events = harness_testing::drain_events(rx, 1, std::time::Duration::from_secs(3)).await;
    let started: Vec<u32> = events
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::ModelCallStarted(e) => Some(e),
            _ => None,
        })
        .filter_map(|t| t.turn)
        .collect();
    assert_eq!(started, [1, 1], "the failed call and the retry both attempt turn 1");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_is_journaled_with_the_reply_and_reported_with_tool_io() {
    let usage = harness_core::Usage { input_tokens: 7, output_tokens: 3, ..Default::default() };
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_use("c1", "echo", json!({"text": "hi"})).usage(usage),
        Step::text("done"),
    ]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(provider, Arc::new(StepOnce)).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = harness_testing::drain_events(rx, 1, std::time::Duration::from_secs(3)).await;

    let appended: Vec<Option<harness_core::Usage>> = journal
        .events_of(handle.id())
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::MessageAppended(e) => Some(e),
            _ => None,
        })
        .map(|m| m.usage)
        .collect();
    assert_eq!(appended, [None, Some(usage), None], "prompt, reply, tool results");

    let find = |kind: &str| events.iter().find(|e| e.tag() == kind);
    let completed = find("model_call_completed").unwrap();
    let Event::ModelCallCompleted(completed) = completed.as_ref() else {
        panic!("{:?}", completed)
    };
    assert_eq!((completed.turn, completed.usage), (Some(1), usage));
    let started = find("tool_call_started").unwrap();
    let Event::ToolCallStarted(started) = started.as_ref() else { panic!("{:?}", started) };
    assert_eq!(started.input, json!({"text": "hi"}));
    let done = find("tool_call_completed").unwrap();
    let Event::ToolCallCompleted(done) = done.as_ref() else { panic!("{:?}", done) };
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SampleTwice".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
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
    let provider =
        Arc::new(ScriptedProvider::new(vec![Step::text("a").usage(usage), Step::text("b")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(provider, Arc::new(SampleTwice));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "b");
    let events = harness_testing::drain_events(rx, 1, std::time::Duration::from_secs(3)).await;
    let samples: Vec<harness_core::Usage> = events
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::ModelCallCompleted(e) => Some(e),
            _ => None,
        })
        .map(|s| s.usage)
        .collect();
    assert_eq!(samples, [usage, harness_core::Usage::default()]);
    let started = events.iter().filter_map(|e| match e.as_ref() {
        Event::ModelCallStarted(e) => Some(e),
        _ => None,
    });
    assert!(started.into_iter().all(|s| s.turn.is_none()), "samples attempt no turn");
    harness.shutdown().await;
}

/// Makes each call's first attempt against a provider that fails, then lets the call through.
struct FailFirstAttempt;

#[async_trait]
impl Middleware<ModelCall> for FailFirstAttempt {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let failing = Arc::new(ScriptedProvider::new(vec![Step::error("transient")]));
        let first = next.clone().run(ModelCallReq { provider: failing, ..req.clone() }).await;
        assert!(first.is_err());
        next.run(req).await
    }
}

/// Samples twice concurrently and returns the first.
struct TwoSamples;

#[async_trait]
impl Policy for TwoSamples {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "TwoSamples".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let (a, b) = tokio::join!(session.sample(request.clone()), session.sample(request));
        let (a, _b) = (a?, b?);
        Ok(a.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_samples_number_their_attempts_separately_and_append_nothing() {
    let usage = harness_core::Usage { input_tokens: 4, output_tokens: 2, ..Default::default() };
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::text("a").usage(usage),
        Step::text("b").usage(usage),
    ]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(provider, Arc::new(TwoSamples)).layer_model(Arc::new(FailFirstAttempt));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = harness_testing::drain_events(rx, 1, std::time::Duration::from_secs(3)).await;

    let mut attempts: Vec<(u64, u32)> = events
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::ModelAttemptStarted(e) => Some(e),
            _ => None,
        })
        .map(|a| (a.call, a.attempt))
        .collect();
    attempts.sort();
    assert_eq!(attempts, [(1, 1), (1, 2), (2, 1), (2, 2)]);
    let failed = events.iter().filter(|e| matches!(e.as_ref(), Event::ModelAttemptFailed(_)));
    assert_eq!(failed.count(), 2);

    let appended: Vec<Option<harness_core::Usage>> = journal
        .events_of(handle.id())
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::MessageAppended(e) => Some(e),
            _ => None,
        })
        .map(|m| m.usage)
        .collect();
    assert_eq!(appended, [None], "only the prompt is appended");
    assert_eq!(handle.snapshot().turn, 0);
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
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(StepOnce))
        .layer_model(Arc::new(Stuck));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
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
    async fn append(&self, events: &[Arc<harness_core::Event>]) -> Result<()> {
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

/// Drops a push under a timeout, then pushes again.
struct DropPush;

#[async_trait]
impl Policy for DropPush {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "DropPush".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let abandoned = std::time::Duration::from_millis(10);
        let first = tokio::time::timeout(abandoned, session.push(Message::user("a"))).await;
        assert!(first.is_err(), "the push is still journaling");
        assert!(session.history().is_empty());
        session.push(Message::user("b")).await?;
        let history: Vec<String> = session.history().iter().map(|m| m.text()).collect();
        Ok(Arc::new(Message::assistant(history.join(","))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_dropped_mid_write_takes_effect_before_the_next() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(Arc::new(SlowJournal(journal.clone()))).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(DropPush));
    let handle = harness.spawn(agent).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "a,b");
    harness.shutdown().await;
}

/// Signals that it was called, then never returns.
struct Hang(Arc<tokio::sync::Notify>);

#[async_trait]
impl harness_core::DynTool for Hang {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "hang".into(),
            description: "Never return.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AnswerThreeWays".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let results = |session: &Session, outcome: &Outcome| -> Vec<(String, String, bool)> {
            let results = session.tool_results(outcome).into_iter();
            results
                .map(|r| (r.id.clone(), harness_core::render_text(&r.content), r.is_error))
                .collect()
        };
        let request = session.build_request().await?;
        let sampled = session.sample(request.clone()).await?;
        let outcome = session.call(request).await?;
        assert!(results(session, &sampled).is_empty(), "a sample is not in the history");
        assert!(results(session, &outcome).is_empty(), "nothing is answered yet");

        let pushed = harness_core::ToolResult {
            id: "p".into(),
            content: harness_core::text_content("pushed"),
            is_error: false,
            error_kind: None,
        };
        session.push(Message::tool_results(vec![pushed])).await?;
        assert_eq!(results(session, &outcome), [("p".into(), "pushed".into(), false)]);

        let one_at_a_time = NonZeroUsize::MIN;
        assert!(matches!(session.dispatch(one_at_a_time).await, Err(Error::Cancelled)));
        assert_eq!(
            results(session, &outcome),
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
        Step::tool_uses(vec![
            ("e", "echo", json!({"text": "hi"})),
            ("p", "echo", json!({"text": "unused"})),
            ("h", "hang", json!({})),
        ])
    };
    let provider = Arc::new(ScriptedProvider::new(vec![uses(), uses()]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let entered = Arc::new(tokio::sync::Notify::new());
    let agent = Agent::new(provider, Arc::new(AnswerThreeWays))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(Hang(entered.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ReportRestored".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let report = format!("{} of {}", session.restored_len(), session.history().len());
        Ok(Arc::new(Message::assistant(report)))
    }
}

/// Calls the model once and leaves its tool uses unanswered.
struct CallOnce;

#[async_trait]
impl Policy for CallOnce {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "CallOnce".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.call(request).await?.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_counts_the_journaled_history_and_its_repair_but_not_new_input() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let report =
        || Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ReportRestored));
    let fresh = harness.spawn(report().instructions("be brief")).prompt("go").execute().await;
    assert_eq!(fresh.unwrap().join().await.unwrap().text(), "0 of 2");

    let provider = Arc::new(ScriptedProvider::new(vec![Step::tool_use("c1", "echo", json!({}))]));
    let agent = Agent::new(provider, Arc::new(CallOnce)).instructions("be brief");
    let first = harness.spawn(agent).prompt("go").execute().await.unwrap();
    first.join().await.unwrap();
    let id = first.id();

    let repaired = harness.resume(id, report()).execute().await.unwrap();
    let text = repaired.join().await.unwrap().text();
    assert_eq!(text, "4 of 4", "instructions, prompt, reply, and the repair answering its call");
    let prompted = harness.resume(id, report()).prompt("again").execute().await.unwrap();
    assert_eq!(prompted.join().await.unwrap().text(), "4 of 5", "the prompt is new input");
    harness.shutdown().await;
}

/// A scripted provider that gives its model another name.
struct Named(&'static str, ScriptedProvider);

impl Provider for Named {
    fn model(&self) -> &str {
        self.0
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        self.1.complete(request)
    }
}

/// Samples from the provider it holds, then calls the agent's.
struct SampleElsewhere(Arc<Named>);

#[async_trait]
impl Policy for SampleElsewhere {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SampleElsewhere".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        let mut aside = request.clone();
        aside.params.temperature = Some(0.5);
        let other: Arc<dyn Provider> = self.0.clone();
        let sampled = session.sample_from(&other, aside).await?;
        assert_eq!(sampled.message.text(), "aside");
        assert_eq!(session.history().len(), 1);
        Ok(session.call(request).await?.message)
    }
}

/// Keeps the model each call was about to request.
struct Models(Mutex<Vec<String>>);

#[async_trait]
impl Middleware<ModelCall> for Models {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.0.lock().unwrap().push(req.provider.model().to_string());
        next.run(req).await
    }
}

#[tokio::test]
async fn a_sample_from_another_provider_runs_the_agents_layers_and_names_its_model() {
    let other = Arc::new(Named("other", ScriptedProvider::new([Step::text("aside")])));
    let own = Arc::new(Named("own", ScriptedProvider::new([Step::text("answer")])));
    let models = Arc::new(Models(Mutex::default()));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(own.clone(), Arc::new(SampleElsewhere(other.clone())))
        .layer_model(models.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "answer");
    harness.shutdown().await;

    assert_eq!(*models.0.lock().unwrap(), ["other", "own"]);
    let temperatures = |named: &Named| -> Vec<Option<f32>> {
        named.1.requests().iter().map(|request| request.params.temperature).collect()
    };
    assert_eq!(temperatures(&other), [Some(0.5)]);
    assert_eq!(temperatures(&own), [None]);
    let completed: Vec<_> = journal
        .records()
        .iter()
        .filter_map(|record| match &*record.event {
            Event::ModelCallCompleted(e) => Some((e.turn, e.model.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(completed, [(None, Some("other".into())), (Some(1), Some("own".into()))]);
}
