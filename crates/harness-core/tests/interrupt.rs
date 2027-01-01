//! Interrupting an agent: what it cancels, what it leaves running, and the history it leaves.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::SOON;
use common::calls;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Lifetime;
use harness_core::NoopJournal;
use harness_core::middleware::*;
use harness_core::*;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// A tool named `hang` that says it started, then runs until its call is stopped. Keeps the
/// cancel token of every call.
#[derive(Default)]
struct Hang {
    started: Arc<Notify>,
    tokens: Mutex<Vec<CancellationToken>>,
}

impl Hang {
    fn calls(&self) -> usize {
        self.tokens.lock().unwrap().len()
    }

    fn all_stopped(&self) -> bool {
        self.tokens.lock().unwrap().iter().all(CancellationToken::is_cancelled)
    }
}

#[async_trait]
impl DynTool for Hang {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hang".into(),
            description: "Run until stopped.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        self.tokens.lock().unwrap().push(cx.cancel_token());
        self.started.notify_one();
        std::future::pending().await
    }
}

/// Runs until the model answers, running at most `concurrency` tool calls at a time; after an
/// interrupt, tells the model to go on and runs again.
struct Persist {
    interrupts: AtomicUsize,
    concurrency: NonZeroUsize,
}

impl Persist {
    fn new(concurrency: NonZeroUsize) -> Self {
        Self { interrupts: AtomicUsize::new(0), concurrency }
    }
}

#[async_trait]
impl Policy for Persist {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Persist".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        loop {
            match run_to_answer(session, self.concurrency).await {
                Err(Error::Interrupted) => {
                    self.interrupts.fetch_add(1, Ordering::SeqCst);
                    session.push(Message::user("go on")).await?;
                }
                result => return result,
            }
        }
    }
}

async fn run_to_answer(session: &mut Session, concurrency: NonZeroUsize) -> Result<Arc<Message>> {
    loop {
        let request = session.build_request().await?;
        let outcome = session.step(request, concurrency).await?;
        if outcome.tool_uses().is_empty() {
            return Ok(outcome.message);
        }
    }
}

/// The text and error flag of the result answering tool use `id`.
fn result_of(history: &[Arc<Message>], id: &str) -> (String, bool) {
    history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(Block::as_tool_result)
        .find(|r| r.id == id)
        .map(|r| (render_text(&r.content), r.is_error))
        .unwrap_or_else(|| panic!("tool use {id} has no result"))
}

/// The error and cancel cause of `agent`'s `AgentFinished`.
fn finished(journal: &MemoryJournal, agent: AgentId) -> (Option<String>, Option<CancelCause>) {
    journal
        .events_of(agent)
        .iter()
        .find_map(|e| match e.as_ref() {
            Event::AgentFinished(f) => Some((f.error.clone(), f.cancel_cause)),
            _ => None,
        })
        .expect("the agent finished")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_tool_call_is_answered_cancelled_and_the_agent_goes_on() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "hang", json!({})),
        Step::text("done"),
    ]));
    let policy = Arc::new(Persist::new(NonZeroUsize::new(16).unwrap()));
    let agent = Agent::new(provider.clone(), policy.clone()).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    handle.interrupt(None).unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 1);
    assert!(hang.all_stopped(), "the tool saw the interrupt through its cancel token");
    let snapshot = handle.snapshot();
    check_tool_pairing(&snapshot.history).unwrap();
    assert_eq!(result_of(&snapshot.history, "c1"), ("cancelled".into(), true));
    assert_eq!(snapshot.turn, 2);
    let last = provider.requests().pop().unwrap();
    assert_eq!(last.messages.last().unwrap().text(), "go on");
    assert_eq!(finished(&journal, handle.id()), (None, None), "an interrupt is not a cancel");
    harness.shutdown().await;
}

// On one thread, so the call cannot end between the interrupt and the cancel.
#[tokio::test]
async fn a_cancel_while_an_interrupted_call_still_stops_is_what_the_call_reports() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use("c1", "hang", json!({}))]));
    let policy = Arc::new(Persist::new(NonZeroUsize::MIN));
    let agent = Agent::new(provider, policy.clone()).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    handle.interrupt(None).unwrap();
    handle.cancel();

    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 0, "the policy heard of the cancel only");
    assert_eq!(interrupts(&journal), 0, "the interrupt is not journaled");
    check_tool_pairing(&handle.snapshot().history).unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_model_call_appends_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider =
        Arc::new(ScriptedProvider::new([Step::text("").stall_after(0), Step::text("done")]));
    let agent = Agent::new(provider, Arc::new(Persist::new(NonZeroUsize::new(16).unwrap())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    while !matches!(&*events.recv().await.unwrap(), Event::ModelAttemptStarted(_)) {}
    handle.interrupt(None).unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    let snapshot = handle.snapshot();
    let texts: Vec<String> = snapshot.history.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["go", "go on", "done"]);
    assert_eq!(snapshot.turn, 1, "the interrupted call counts no turn");
    loop {
        if let Event::ModelCallFailed(failed) = &*events.recv().await.unwrap() {
            assert_eq!(failed.error, Error::Interrupted.to_string());
            break;
        }
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_keeps_finished_tool_results_and_never_starts_waiting_calls() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses([
            ("c1", "echo", json!({"text": "a"})),
            ("c2", "hang", json!({})),
            ("c3", "hang", json!({})),
        ]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(Persist::new(NonZeroUsize::MIN)))
        .tool(Arc::new(EchoTool))
        .tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    handle.interrupt(None).unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    let history = handle.snapshot().history.clone();
    check_tool_pairing(&history).unwrap();
    assert_eq!(result_of(&history, "c1"), ("echoed: a".into(), false));
    assert_eq!(result_of(&history, "c2"), ("cancelled".into(), true));
    assert_eq!(result_of(&history, "c3"), ("cancelled".into(), true));
    assert_eq!(hang.calls(), 1, "a call waiting to start never starts");
    harness.shutdown().await;
}

/// Calls the model, then waits for `paused` to be released before dispatching. The dispatch
/// must fail with `Interrupted`; then runs until the model answers.
struct PauseBeforeDispatch {
    paused: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Policy for PauseBeforeDispatch {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PauseBeforeDispatch".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.call(request).await?;
        self.paused.notify_one();
        self.release.notified().await;
        assert!(matches!(
            session.dispatch(NonZeroUsize::new(16).unwrap()).await,
            Err(Error::Interrupted)
        ));
        assert!(session.unanswered_tool_uses().is_empty(), "the interrupt answered the tool use");
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_between_session_calls_fails_the_next_one() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "hang", json!({})),
        Step::text("ok"),
    ]));
    let (paused, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let policy = PauseBeforeDispatch { paused: paused.clone(), release: release.clone() };
    let agent = Agent::new(provider, Arc::new(policy)).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    paused.notified().await;
    handle.interrupt(None).unwrap();
    release.notify_one();

    assert_eq!(handle.join().await.unwrap().text(), "ok");
    assert_eq!(hang.calls(), 0, "the interrupted tool use was never run");
    assert_eq!(result_of(&handle.snapshot().history, "c1"), ("cancelled".into(), true));
    harness.shutdown().await;
}

/// Waits for a delivery, then runs on it until the model answers.
struct Receive;

#[async_trait]
impl Policy for Receive {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Receive".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let delivery = session.recv().await?;
        session.push(Message::new(Role::User, delivery.into_content())).await?;
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_while_waiting_for_input_does_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let agent = Agent::new(provider, Arc::new(Receive));
    let handle = harness.spawn(agent).execute().await.unwrap();
    handle.interrupt(None).unwrap();
    main.interrupt(handle.id(), None).unwrap();
    main.send(handle.id(), text_content("question")).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "answer");

    handle.interrupt(None).unwrap();
    let err = main.interrupt(handle.id(), None).unwrap_err();
    assert!(matches!(err, Error::Unreachable(id) if id == handle.id()), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_are_interrupted_by_id_and_unknown_ids_fail() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let cx = Cx::for_test(&harness);
    for id in [AgentId::new(), main.id(), harness.reserve_inbox().id()] {
        let err = main.interrupt(id, None).unwrap_err();
        assert!(matches!(err, Error::Unreachable(got) if got == id), "got: {err:?}");
        let err = cx.interrupt(id, None).unwrap_err();
        assert!(matches!(err, Error::Unreachable(got) if got == id), "got: {err:?}");
    }

    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "hang", json!({})),
        Step::text("done"),
    ]));
    let policy = Arc::new(Persist::new(NonZeroUsize::new(16).unwrap()));
    let agent = Agent::new(provider, policy.clone()).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    cx.interrupt(handle.id(), None).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 1);
    harness.shutdown().await;
}

/// A tool named `interrupt` that interrupts its own agent, then stops when the interrupt reaches
/// it.
struct InterruptSelf;

#[async_trait]
impl DynTool for InterruptSelf {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "interrupt".into(),
            description: "Interrupt this agent.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        cx.interrupt(cx.agent_id(), None)?;
        cx.cancel_token().cancelled().await;
        Err(ToolError::Cancelled(CancelCause::Cancelled))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_can_interrupt_its_own_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "interrupt", json!({})),
        Step::text("done"),
    ]));
    let policy = Arc::new(Persist::new(NonZeroUsize::new(16).unwrap()));
    let agent = Agent::new(provider, policy.clone()).tool(Arc::new(InterruptSelf));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(result_of(&handle.snapshot().history, "c1"), ("cancelled".into(), true));
    harness.shutdown().await;
}

/// Says it started, then runs until cancelled.
struct WaitForCancel(Arc<Notify>);

#[async_trait]
impl Policy for WaitForCancel {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "WaitForCancel".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        self.0.notify_one();
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

fn waiting(started: &Arc<Notify>) -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(WaitForCancel(started.clone())))
}

/// The sub-agents a call spawned: one that belongs to the call, which the call joins, and one
/// spawned to outlive it.
#[derive(Default)]
struct Spawned {
    call_started: Arc<Notify>,
    kept_started: Arc<Notify>,
    call: Mutex<Option<AgentId>>,
    kept: Mutex<Option<AgentId>>,
}

impl Spawned {
    /// Spawn both through `cx` and join the one that belongs to the call.
    async fn spawn_and_join(&self, cx: &Cx) -> Result<()> {
        let kept = cx.spawn(waiting(&self.kept_started), Lifetime::Agent).execute().await?;
        *self.kept.lock().unwrap() = Some(kept.id());
        let started = Arc::new(Notify::new());
        let call = cx.spawn(waiting(&started), Lifetime::Call).execute().await?;
        *self.call.lock().unwrap() = Some(call.id());
        started.notified().await;
        self.call_started.notify_one();
        call.join().await?;
        Ok(())
    }

    fn ids(&self) -> (AgentId, AgentId) {
        (self.call.lock().unwrap().unwrap(), self.kept.lock().unwrap().unwrap())
    }
}

/// On the first context update only, spawns sub-agents and joins one of them.
#[derive(Default)]
struct SpawnInContext {
    spawned: Spawned,
    done: AtomicBool,
}

#[async_trait]
impl Middleware<ContextUpdate> for SpawnInContext {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        if !self.done.swap(true, Ordering::SeqCst) {
            self.spawned.spawn_and_join(&input.cx).await?;
        }
        next.run(input).await
    }
}

/// The sequence number of `agent`'s `AgentFinished`.
fn finished_seq(journal: &MemoryJournal, agent: AgentId) -> u64 {
    let records = journal.records();
    let finished =
        records.iter().find(|r| matches!(&*r.event, Event::AgentFinished(f) if f.agent == agent));
    finished.expect("the agent finished").seq
}

/// The sequence number of the first model reply `agent` appended.
fn reply_seq(journal: &MemoryJournal, agent: AgentId) -> u64 {
    let records = journal.records();
    let reply = records.iter().find(
        |r| matches!(&*r.event, Event::MessageAppended(m) if m.agent == agent && m.stop.is_some()),
    );
    reply.expect("the agent replied").seq
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_context_update_ends_the_sub_agents_of_its_call_only() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let layer = Arc::new(SpawnInContext::default());
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let policy = Arc::new(Persist::new(NonZeroUsize::new(16).unwrap()));
    let agent = Agent::new(provider, policy.clone()).layer_context(layer.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    layer.spawned.kept_started.notified().await;
    layer.spawned.call_started.notified().await;
    handle.interrupt(None).unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 1);
    let (call, kept) = layer.spawned.ids();
    assert!(finished_seq(&journal, call) < reply_seq(&journal, handle.id()));
    assert_eq!(finished(&journal, call).1, Some(CancelCause::Cancelled));
    assert_eq!(
        finished(&journal, kept).1,
        Some(CancelCause::ParentFinished),
        "a sub-agent spawned to outlive the call runs until its parent finishes"
    );
    let checkpoints = journal.events_of(handle.id());
    assert!(!checkpoints.iter().any(|e| matches!(e.as_ref(), Event::ContextCheckpoint(_))));
    harness.shutdown().await;
}

/// A tool named `nest` that spawns sub-agents, then calls `hang` and joins its sub-agent at once.
struct Nest {
    spawned: Spawned,
    tools: Arc<ToolSet>,
}

#[async_trait]
impl DynTool for Nest {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "nest".into(),
            description: "Call a tool and a sub-agent.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let nested = cx.invoke_tool(self.tools.clone(), "hang", json!({}));
        let (nested, joined) = tokio::join!(nested, self.spawned.spawn_and_join(&cx));
        joined?;
        nested
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_tool_call_ends_its_nested_calls_and_the_sub_agents_of_its_call() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let tools = Arc::new(ToolSet::new(vec![hang.clone() as Arc<dyn DynTool>]).unwrap());
    let nest = Arc::new(Nest { spawned: Spawned::default(), tools });
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("c1", "nest", json!({})),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(Persist::new(NonZeroUsize::new(16).unwrap())))
        .tool(nest.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    nest.spawned.kept_started.notified().await;
    nest.spawned.call_started.notified().await;
    handle.interrupt(None).unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert!(hang.all_stopped(), "the nested call saw the interrupt");
    let (call, kept) = nest.spawned.ids();
    let result = journal.records().iter().find_map(|r| match &*r.event {
        Event::MessageAppended(m) if m.agent == handle.id() && m.message.role == Role::Tool => {
            Some(r.seq)
        }
        _ => None,
    });
    assert!(finished_seq(&journal, call) < result.unwrap(), "the call waited for its sub-agent");
    assert_eq!(finished(&journal, call).1, Some(CancelCause::Cancelled));
    assert_eq!(finished(&journal, kept).1, Some(CancelCause::ParentFinished));
    assert_eq!(result_of(&handle.snapshot().history, "c1"), ("cancelled".into(), true));
    harness.shutdown().await;
}

/// A tool named `quit` that cancels the token its `Cx` hands it, then fails as a cancel does.
struct Quit;

#[async_trait]
impl DynTool for Quit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "quit".into(),
            description: "Cancel this call.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        cx.cancel_token().cancel();
        Err(ToolError::Cancelled(CancelCause::Cancelled))
    }
}

/// A tool named `keep` that keeps its call's token and returns at once.
#[derive(Default)]
struct Keep(Mutex<Option<CancellationToken>>);

#[async_trait]
impl DynTool for Keep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "keep".into(),
            description: "Keep the call's token.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        *self.0.lock().unwrap() = Some(cx.cancel_token());
        Ok(ToolValue::text("kept"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_cancelling_its_token_stops_nothing_but_its_own_work() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let keep = Arc::new(Keep::default());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses([("q1", "quit", json!({})), ("k1", "keep", json!({}))]),
        Step::text("done"),
    ]));
    let policy = Arc::new(Persist::new(NonZeroUsize::new(16).unwrap()));
    let agent = Agent::new(provider, policy.clone()).tool(Arc::new(Quit)).tool(keep.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 0, "nothing was interrupted");
    let history = handle.snapshot().history.clone();
    assert_eq!(result_of(&history, "q1"), ("cancelled".into(), true));
    assert_eq!(result_of(&history, "k1"), ("kept".into(), false));
    let token = keep.0.lock().unwrap().clone().unwrap();
    assert!(token.is_cancelled(), "a call's token is cancelled when the call ends");
    harness.shutdown().await;
}

/// Cancels a token from the agent's own `Cx`, then runs until the model answers.
struct CancelAgentToken;

#[async_trait]
impl Policy for CancelAgentToken {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "CancelAgentToken".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let token = session.cx().cancel_token();
        token.cancel();
        assert!(!session.cx().cancel_token().is_cancelled(), "each token is a child");
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_agents_cancel_token_does_not_cancel_the_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let agent = Agent::new(provider, Arc::new(CancelAgentToken));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(finished(&journal, handle.id()), (None, None), "the agent was not cancelled");
    harness.shutdown().await;
}

/// A tool named `outer` that calls `quit` and `keep` through `invoke_tool`, then reports whether
/// its own token survived them and whether `keep`'s token ended with its call.
struct Outer {
    keep: Arc<Keep>,
    tools: Arc<ToolSet>,
}

#[async_trait]
impl DynTool for Outer {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "outer".into(),
            description: "Call nested tools.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let quit = cx.invoke_tool(self.tools.clone(), "quit", json!({})).await;
        assert!(
            matches!(quit, Err(ToolError::Failed { .. })),
            "nobody cancelled the call: {quit:?}"
        );
        cx.invoke_tool(self.tools.clone(), "keep", json!({})).await?;
        tokio::task::yield_now().await;
        let nested = self.keep.0.lock().unwrap().clone().expect("keep ran");
        let report =
            format!("outer {} nested {}", cx.cancel_token().is_cancelled(), nested.is_cancelled());
        Ok(ToolValue::text(report))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_call_has_its_own_token_that_ends_with_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let keep = Arc::new(Keep::default());
    let nested = vec![Arc::new(Quit) as Arc<dyn DynTool>, keep.clone()];
    let outer = Outer { keep, tools: Arc::new(ToolSet::new(nested).unwrap()) };
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("o1", "outer", json!({})),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(Persist::new(NonZeroUsize::new(16).unwrap())))
        .tool(Arc::new(outer));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let result = result_of(&handle.snapshot().history, "o1");
    assert_eq!(result, ("outer false nested true".into(), false));
    harness.shutdown().await;
}

/// On the first model call only, cancels the token its `Cx` hands it and fails as a cancel does.
#[derive(Default)]
struct CancelOwnCall(AtomicBool);

#[async_trait]
impl Middleware<ModelCall> for CancelOwnCall {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        if !self.0.swap(true, Ordering::SeqCst) {
            req.cx.cancel_token().cancel();
            return Err(Error::Cancelled);
        }
        next.run(req).await
    }
}

/// Runs until the model answers; if that fails, records the error and runs again.
#[derive(Default)]
struct RetryOnce(Mutex<Option<Error>>);

#[async_trait]
impl Policy for RetryOnce {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RetryOnce".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        match run_to_answer(session, NonZeroUsize::new(16).unwrap()).await {
            Err(e) => *self.0.lock().unwrap() = Some(e),
            ok => return ok,
        }
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_call_failing_as_a_cancel_without_one_fails_as_an_ordinary_error() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let policy = Arc::new(RetryOnce::default());
    let agent =
        Agent::new(provider, policy.clone()).layer_model(Arc::new(CancelOwnCall::default()));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let error = policy.0.lock().unwrap().take();
    assert!(matches!(error, Some(Error::Failed(_))), "got: {error:?}");
    assert_eq!(finished(&journal, handle.id()), (None, None), "the agent was not cancelled");
    harness.shutdown().await;
}

/// Runs one step, then waits for `release` and runs until the model answers.
struct PauseAfterStep {
    paused: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Policy for PauseAfterStep {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PauseAfterStep".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.step(request, NonZeroUsize::new(16).unwrap()).await?;
        self.paused.notify_one();
        self.release.notified().await;
        assert!(matches!(
            run_to_answer(session, NonZeroUsize::new(16).unwrap()).await,
            Err(Error::Interrupted)
        ));
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

/// Keeps the token of every model call it sees.
#[derive(Default)]
struct KeepModelTokens(Mutex<Vec<CancellationToken>>);

#[async_trait]
impl Middleware<ModelCall> for KeepModelTokens {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.0.lock().unwrap().push(req.cx.cancel_token());
        next.run(req).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_after_a_call_returned_leaves_its_result() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("k1", "keep", json!({})),
        Step::text("done"),
    ]));
    let (paused, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let policy = PauseAfterStep { paused: paused.clone(), release: release.clone() };
    let kept = Arc::new(KeepModelTokens::default());
    let agent = Agent::new(provider.clone(), Arc::new(policy))
        .tool(Arc::new(Keep::default()))
        .layer_model(kept.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    paused.notified().await;
    assert!(kept.0.lock().unwrap()[0].is_cancelled(), "a model call's token ends with it");
    handle.interrupt(None).unwrap();
    release.notify_one();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(result_of(&handle.snapshot().history, "k1"), ("kept".into(), false));
    assert_eq!(
        provider.calls(),
        2,
        "only the call after the interrupt was interrupted, before the model"
    );
    harness.shutdown().await;
}

/// Runs on its prompt until the model answers.
struct ToAnswer;

#[async_trait]
impl Policy for ToAnswer {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ToAnswer".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

/// On every context update, spawns a sub-agent that hangs in a tool call, and joins it.
struct JoinHangingSubAgent {
    hang: Arc<Hang>,
    spawned: Mutex<Option<AgentId>>,
}

#[async_trait]
impl Middleware<ContextUpdate> for JoinHangingSubAgent {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        let provider = Arc::new(ScriptedProvider::new([Step::tool_use("h", "hang", json!({}))]));
        let sub = Agent::new(provider, Arc::new(ToAnswer)).tool(self.hang.clone());
        let reserved = input.cx.reserve_inbox();
        *self.spawned.lock().unwrap() = Some(reserved.id());
        let sub = input.cx.spawn(sub, Lifetime::Call).prompt("work").inbox(&reserved);
        sub.execute().await?.join().await?;
        next.run(input).await
    }
}

/// Prepares one request and returns its error's text.
struct PrepareError;

#[async_trait]
impl Policy for PrepareError {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PrepareError".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let error = session.build_request().await.expect_err("the preparation fails");
        Ok(Arc::new(Message::assistant(format!("{error:?}"))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sub_agents_interrupt_is_an_ordinary_failure_of_the_call_that_joined_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let hang = Arc::new(Hang::default());
    let layer = Arc::new(JoinHangingSubAgent { hang: hang.clone(), spawned: Mutex::default() });
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PrepareError))
        .layer_context(layer.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    let sub = layer.spawned.lock().unwrap().unwrap();
    main.interrupt(sub, None).unwrap();

    let error = handle.join().await.unwrap().text();
    assert!(error.starts_with("Failed("), "got: {error}");
    harness.shutdown().await;
}

/// A tool named `wait` that waits for a delivery to this agent, then runs until stopped.
struct WaitThenHang(Arc<Notify>);

#[async_trait]
impl DynTool for WaitThenHang {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "wait".into(),
            description: "Wait for a delivery.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        cx.wait_for_delivery().await?;
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_waiting_for_a_delivery_does_not_start_new_work() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    main.send(reservation.id(), text_content("queued")).unwrap();
    let started = Arc::new(Notify::new());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("w1", "wait", json!({})),
        Step::text("done"),
    ]));
    let policy = Arc::new(Persist::new(NonZeroUsize::new(16).unwrap()));
    let agent = Agent::new(provider, policy.clone()).tool(Arc::new(WaitThenHang(started.clone())));
    let handle = harness.spawn(agent).prompt("go").inbox(&reservation).execute().await.unwrap();
    started.notified().await;
    handle.interrupt(None).unwrap();

    let joined = tokio::time::timeout(Duration::from_secs(5), handle.join()).await;
    assert_eq!(joined.expect("the interrupt reached the tool").unwrap().text(), "done");
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 1);
    harness.shutdown().await;
}

/// Waits for `release`, then for a delivery through its own `Cx`, then runs on it until the model
/// answers.
struct WaitThenWork {
    paused: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Policy for WaitThenWork {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "WaitThenWork".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        self.paused.notify_one();
        self.release.notified().await;
        session.cx().wait_for_delivery().await?;
        let delivery = session.try_recv()?.expect("a delivery is queued");
        session.push(Message::new(Role::User, delivery.into_content())).await?;
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_waiting_for_a_delivery_starts_new_work() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let (paused, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let policy = WaitThenWork { paused: paused.clone(), release: release.clone() };
    let handle = harness.spawn(Agent::new(provider, Arc::new(policy))).execute().await.unwrap();
    paused.notified().await;
    handle.interrupt(None).unwrap();
    main.send(handle.id(), text_content("question")).unwrap();
    release.notify_one();
    assert_eq!(handle.join().await.unwrap().text(), "answer", "the wait discarded the interrupt");
    harness.shutdown().await;
}

/// Waits until agent `id` waits for input.
async fn waiting_for_input(harness: &Harness, id: AgentId) {
    let waiting =
        || harness.live_agents().iter().any(|agent| agent.id == id && agent.waiting_for_input);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !waiting() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the agent waits for input");
}

/// Waits for input until released, dropping the wait, then runs until the model answers.
struct DropWaitThenAnswer(Arc<Notify>);

#[async_trait]
impl Policy for DropWaitThenAnswer {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "DropWaitThenAnswer".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        tokio::select! {
            _ = session.recv() => return Err(Error::Failed("unexpected delivery".into())),
            _ = self.0.notified() => {}
        }
        run_to_answer(session, NonZeroUsize::new(16).unwrap()).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_during_a_dropped_wait_does_not_reach_the_work_after_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let release = Arc::new(Notify::new());
    let agent = Agent::new(provider, Arc::new(DropWaitThenAnswer(release.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    waiting_for_input(&harness, handle.id()).await;
    handle.interrupt(None).unwrap();
    release.notify_one();
    assert_eq!(handle.join().await.unwrap().text(), "answer");
    harness.shutdown().await;
}

/// Closes its inbox and interrupts itself, with a note, before waiting for input with
/// [`Session::recv`], then again before waiting with its own `Cx`; then takes the queued delivery.
struct CloseInterruptWait;

fn interrupted(result: Result<impl std::fmt::Debug>) -> Result<()> {
    match result {
        Err(Error::Interrupted) => Ok(()),
        other => Err(Error::Failed(format!("expected Interrupted, got {other:?}"))),
    }
}

#[async_trait]
impl Policy for CloseInterruptWait {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "CloseInterruptWait".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let me = session.cx().agent_id();
        session.cx().close_inbox(me)?;
        session.cx().interrupt(me, Some(text_content("stop")))?;
        interrupted(session.recv().await.map(|d| d.into_content().len()))?;
        session.cx().interrupt(me, None)?;
        interrupted(session.cx().wait_for_delivery().await)?;
        let delivery = session.recv().await?;
        Ok(Arc::new(Message::new(Role::Assistant, delivery.into_content())))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn with_its_inbox_closed_a_wait_reports_an_interrupt_and_takes_nothing() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let reservation = harness.reserve_inbox();
    let id = reservation.id();
    harness.endpoint().send(id, text_content("queued")).unwrap();
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(CloseInterruptWait));
    let handle = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "queued");

    let journaled = journal.events_of(id);
    let interrupts: Vec<bool> = journaled
        .iter()
        .filter_map(|e| match &**e {
            Event::AgentInterrupted(interrupted) => Some(interrupted.note),
            _ => None,
        })
        .collect();
    assert_eq!(interrupts, [true, false], "both are journaled when the agent finishes");
    assert_eq!(handle.snapshot().history.last().unwrap().text(), "stop");
    harness.shutdown().await;
}

/// A journal that holds the append of a context checkpoint until released.
struct GatedCheckpoints {
    inner: MemoryJournal,
    writing: Notify,
    release: Notify,
}

#[async_trait]
impl Journal for GatedCheckpoints {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        if events.iter().any(|e| matches!(e.as_ref(), Event::ContextCheckpoint(_))) {
            self.writing.notify_one();
            self.release.notified().await;
        }
        self.inner.append(events).await
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

/// On the first context update only, replaces the history with a summary.
#[derive(Default)]
struct SummarizeOnce(AtomicBool);

#[async_trait]
impl Middleware<ContextUpdate> for SummarizeOnce {
    async fn handle(
        &self,
        mut input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        if !self.0.swap(true, Ordering::SeqCst) {
            input.history = vec![Arc::new(Message::user("summary"))];
        }
        next.run(input).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_during_a_checkpoint_write_lets_it_complete_and_fails_the_next_call() {
    let journal = Arc::new(GatedCheckpoints {
        inner: MemoryJournal::new(),
        writing: Notify::new(),
        release: Notify::new(),
    });
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("done")]));
    let policy = Arc::new(Persist::new(NonZeroUsize::new(16).unwrap()));
    let agent = Agent::new(provider.clone(), policy.clone())
        .layer_context(Arc::new(SummarizeOnce::default()));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    journal.writing.notified().await;
    handle.interrupt(None).unwrap();
    journal.release.notify_one();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert_eq!(policy.interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(
        provider.calls(),
        1,
        "the call after the checkpoint was interrupted before the model"
    );
    let texts: Vec<String> = handle.snapshot().history.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["summary", "go on", "done"]);
    let events = journal.inner.events_of(handle.id());
    assert!(events.iter().any(|e| matches!(e.as_ref(), Event::ContextCheckpoint(_))));
    harness.shutdown().await;
}

/// A [`MemoryJournal`] that keeps the events of each append together.
#[derive(Default)]
struct Appends {
    journal: MemoryJournal,
    appends: Mutex<Vec<Vec<Arc<Event>>>>,
}

impl Appends {
    /// The tags of each append that holds an event of `agent`, in order.
    fn tags(&self, agent: AgentId) -> Vec<Vec<String>> {
        let appends = self.appends.lock().unwrap();
        let of_agent = appends.iter().filter(|events| events[0].agent() == Some(agent));
        of_agent.map(|events| events.iter().map(|e| e.tag().to_string()).collect()).collect()
    }
}

#[async_trait]
impl Journal for Appends {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.journal.append(events).await?;
        self.appends.lock().unwrap().push(events.to_vec());
        Ok(())
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.journal.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.journal.agents()
    }
}

/// Runs until the model answers. On an interrupt, keeps whether the session reads as
/// interrupted, then fails with it.
#[derive(Default)]
struct StopOnInterrupt {
    interrupted: AtomicBool,
}

#[async_trait]
impl Policy for StopOnInterrupt {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "StopOnInterrupt".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let result = run_to_answer(session, NonZeroUsize::new(16).unwrap()).await;
        self.interrupted.store(session.is_interrupted(), Ordering::SeqCst);
        result
    }
}

/// Waits until `events` has seen `n` text deltas.
async fn text_deltas(events: &mut Events, n: usize) {
    let mut seen = 0;
    while seen < n {
        if let Event::TextDelta(_) = &*events.recv().await.unwrap() {
            seen += 1;
        }
    }
}

/// The text of each message `agent` appended, and the note flag of each interrupt it journaled.
fn journaled(journal: &MemoryJournal, agent: AgentId) -> Vec<String> {
    let events = journal.events_of(agent);
    let described = events.iter().filter_map(|e| match e.as_ref() {
        Event::MessageAppended(m) => Some(format!("{:?}: {}", m.message.role, m.message.text())),
        Event::AgentInterrupted(i) => Some(format!("interrupted, note: {}", i.note)),
        _ => None,
    });
    described.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_is_journaled_in_one_append_after_the_cancelled_results() {
    let journal = Arc::new(Appends::default());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([Step::tool_uses([
        ("c1", "hang", json!({})),
        ("c2", "hang", json!({})),
    ])]));
    let policy = Arc::new(StopOnInterrupt::default());
    let agent = Agent::new(provider, policy.clone()).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    handle.interrupt(None).unwrap();

    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    assert!(policy.interrupted.load(Ordering::SeqCst));
    let appends = journal.tags(handle.id());
    let interrupted = appends.iter().find(|tags| tags.contains(&"interrupted".to_string()));
    assert_eq!(
        interrupted.unwrap(),
        &["message_appended", "message_appended", "interrupted"],
        "{appends:?}"
    );
    let text = journaled(&journal.journal, handle.id());
    assert_eq!(text[2..], ["Tool: cancelled", "Tool: cancelled", "interrupted, note: false"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_note_is_appended_as_a_user_message_before_the_event() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use("c1", "hang", json!({}))]));
    let policy = Arc::new(StopOnInterrupt::default());
    let agent = Agent::new(provider, policy.clone()).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    handle.interrupt(Some(text_content("use the other file"))).unwrap();

    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    assert!(policy.interrupted.load(Ordering::SeqCst));
    let history = handle.snapshot().history.clone();
    assert_eq!(history.last().unwrap().role, Role::User);
    assert_eq!(history.last().unwrap().text(), "use the other file");
    check_tool_pairing(&history).unwrap();
    let text = journaled(&journal, handle.id());
    assert_eq!(
        text[2..],
        ["Tool: cancelled", "User: use the other file", "interrupted, note: true"],
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_call_keeps_the_text_it_streamed() {
    let journal = Arc::new(Appends::default());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::text("hello world").stall_after(5),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(Persist::new(NonZeroUsize::new(16).unwrap())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    text_deltas(&mut events, 5).await;
    handle.interrupt(None).unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    let snapshot = handle.snapshot();
    let texts: Vec<String> = snapshot.history.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["go", "hello", "go on", "done"]);
    assert_eq!(snapshot.history[1].role, Role::Assistant);
    assert_eq!(snapshot.turn, 2, "the cut-off reply counts a turn");
    let cut_off = journal.journal.events_of(handle.id()).into_iter().find_map(|e| match &*e {
        Event::MessageAppended(m) if m.message.text() == "hello" => Some((m.usage, m.stop.clone())),
        _ => None,
    });
    assert_eq!(cut_off, Some((None, Some(StopReason::Interrupted))));
    assert!(
        journal.tags(handle.id()).contains(&vec!["message_appended".into(), "interrupted".into()]),
        "the reply and the interrupt are one append"
    );
    loop {
        if let Event::ModelCallFailed(failed) = &*events.recv().await.unwrap() {
            assert_eq!(failed.error, Error::Interrupted.to_string());
            break;
        }
    }
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_call_that_streamed_only_whitespace_appends_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::text(" \n\nhello").stall_after(3),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(Persist::new(NonZeroUsize::new(16).unwrap())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    text_deltas(&mut events, 3).await;
    handle.interrupt(None).unwrap();

    assert_eq!(handle.join().await.unwrap().text(), "done");
    let snapshot = handle.snapshot();
    let texts: Vec<String> = snapshot.history.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["go", "go on", "done"]);
    assert_eq!(snapshot.turn, 1, "nothing was appended for the cut-off call");
    harness.shutdown().await;
}

/// Runs the rest of the chain twice and returns the second reply.
struct Twice;

#[async_trait]
impl Middleware<ModelCall> for Twice {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        next.clone().run(req.clone()).await?;
        next.run(req).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_off_reply_holds_only_the_latest_attempt() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::text("abc").streamed(None),
        Step::text("xyz").stall_after(2),
    ]));
    let policy = Arc::new(StopOnInterrupt::default());
    let agent = Agent::new(provider, policy).layer_model(Arc::new(Twice));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    text_deltas(&mut events, 5).await;
    handle.interrupt(None).unwrap();

    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    let history = handle.snapshot().history.clone();
    assert_eq!(history.last().unwrap().text(), "xy");
    harness.shutdown().await;
}

/// Streams `half`, then fails.
struct FailsHalfway;

impl Provider for FailsHalfway {
    fn model(&self) -> &str {
        "fails-halfway"
    }

    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let half = ProviderEvent::Delta(Delta::Text("half".into()));
        let failed = ProviderEvent::Error(ProviderError::stream("the connection was lost"));
        futures::stream::iter([half, failed]).boxed()
    }
}

/// Waits forever once an attempt has failed, as before a retry.
struct BacksOff(Arc<Notify>);

#[async_trait]
impl Middleware<ModelCall> for BacksOff {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        assert!(next.run(req).await.is_err());
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_call_interrupted_before_a_retry_keeps_nothing_of_the_failed_attempt() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let failed = Arc::new(Notify::new());
    let agent = Agent::new(Arc::new(FailsHalfway), Arc::new(StopOnInterrupt::default()))
        .layer_model(Arc::new(BacksOff(failed.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    failed.notified().await;
    handle.interrupt(None).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    assert_eq!(handle.snapshot().history.len(), 1, "only the prompt");
    harness.shutdown().await;
}

/// Makes a second attempt beside the first, and then gives the first up.
struct Hedges;

#[async_trait]
impl Middleware<ModelCall> for Hedges {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let mut first = next.clone().run(req.clone()).boxed();
        assert!(futures::poll!(&mut first).is_pending());
        let mut second = next.run(req).boxed();
        assert!(futures::poll!(&mut second).is_pending());
        drop(first);
        second.await
    }
}

#[tokio::test]
async fn giving_up_an_earlier_attempt_takes_nothing_from_the_latest() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::text("abc").stall_after(2),
        Step::text("xyz").stall_after(2),
    ]));
    let agent = Agent::new(provider, Arc::new(StopOnInterrupt::default()));
    let agent = agent.layer_model(Arc::new(Hedges));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    text_deltas(&mut events, 4).await;
    handle.interrupt(None).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    assert_eq!(handle.snapshot().history.last().unwrap().text(), "xy");
    harness.shutdown().await;
}

/// Samples the model and expects the sample to be interrupted, with the interrupt journaled. Then
/// pushes `next` if given, and returns.
struct SampleThen {
    started: Arc<Notify>,
    next: Option<&'static str>,
}

#[async_trait]
impl Policy for SampleThen {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SampleThen".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        self.started.notify_one();
        assert!(matches!(session.sample(request).await, Err(Error::Interrupted)));
        let records: Vec<Record> = session.records().map(|r| r.unwrap()).collect().await;
        assert!(matches!(*records.last().unwrap().event, Event::AgentInterrupted(_)));
        assert!(session.is_interrupted());
        if let Some(next) = self.next {
            session.push(Message::user(next)).await?;
            assert!(!session.is_interrupted(), "the push came after the interrupt");
        }
        Ok(Arc::new(Message::assistant("done")))
    }
}

async fn sample_interrupted(next: Option<&'static str>) -> Vec<String> {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([Step::text("never").stall_after(0)]));
    let started = Arc::new(Notify::new());
    let agent = Agent::new(provider, Arc::new(SampleThen { started: started.clone(), next }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    started.notified().await;
    handle.interrupt(Some(text_content("stop"))).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    harness.shutdown().await;
    let events = journal.events_of(handle.id());
    let finished = events.iter().position(|e| matches!(**e, Event::AgentFinished(_)));
    assert_eq!(finished, Some(events.len() - 1));
    journaled(&journal, handle.id())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sample_reports_an_interrupt_once_it_is_journaled() {
    let text = sample_interrupted(Some("next")).await;
    assert_eq!(text, ["User: go", "User: stop", "interrupted, note: true", "User: next"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_a_sample_reported_is_journaled_before_the_finish() {
    let text = sample_interrupted(None).await;
    assert_eq!(text, ["User: go", "User: stop", "interrupted, note: true"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_while_waiting_journals_nothing_and_drops_its_note() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let main = harness.endpoint();
    let provider = Arc::new(ScriptedProvider::new([Step::text("answer")]));
    let handle = harness.spawn(Agent::new(provider, Arc::new(Receive))).execute().await.unwrap();
    handle.interrupt(Some(text_content("dropped"))).unwrap();
    main.send(handle.id(), text_content("question")).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "answer");
    assert_eq!(journaled(&journal, handle.id()), ["User: question", "Assistant: answer"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_interrupt_keeps_the_first_note() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use("c1", "hang", json!({}))]));
    let agent = Agent::new(provider, Arc::new(StopOnInterrupt::default())).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    handle.interrupt(Some(text_content("first"))).unwrap();
    handle.interrupt(Some(text_content("second"))).unwrap();

    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    let text = journaled(&journal, handle.id());
    assert_eq!(text[2..], ["Tool: cancelled", "User: first", "interrupted, note: true"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_interrupt_write_fails_the_call_with_the_journal_error() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use("c1", "hang", json!({}))]));
    let agent = Agent::new(provider, Arc::new(StopOnInterrupt::default())).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    journal.fail_after(0);
    handle.interrupt(None).unwrap();

    let err = handle.join().await.unwrap_err();
    assert!(matches!(err, Error::Journal(_)), "got: {err:?}");
    assert!(
        !journal.events_of(handle.id()).iter().any(|e| matches!(**e, Event::AgentInterrupted(_)))
    );
    harness.shutdown().await;
}

/// Returns at once, keeping whether the session it was given reads as interrupted.
#[derive(Default)]
struct Probe {
    interrupted: AtomicBool,
}

#[async_trait]
impl Policy for Probe {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Probe".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        self.interrupted.store(session.is_interrupted(), Ordering::SeqCst);
        Ok(Arc::new(Message::assistant("probed")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_reads_the_interrupt() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let hang = Arc::new(Hang::default());
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use("c1", "hang", json!({}))]));
    let agent = Agent::new(provider, Arc::new(StopOnInterrupt::default())).tool(hang.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    hang.started.notified().await;
    handle.interrupt(None).unwrap();
    assert!(matches!(handle.join().await, Err(Error::Interrupted)));
    let id = handle.id();

    let resumed = async |agent: fn(Agent) -> Agent, prompt: Option<&str>| {
        let probe = Arc::new(Probe::default());
        let agent = agent(Agent::new(Arc::new(ScriptedProvider::new([])), probe.clone()));
        let mut resume = harness.resume(id, agent);
        if let Some(prompt) = prompt {
            resume = resume.prompt(prompt);
        }
        resume.execute().await.unwrap().join().await.unwrap();
        probe.interrupted.load(Ordering::SeqCst)
    };
    assert!(resumed(|a| a, None).await);
    assert!(resumed(|a| a.instructions("new instructions"), None).await);
    assert!(resumed(|a| a, None).await, "the instructions checkpoint keeps the interrupt");
    assert!(!resumed(|a| a, Some("go on")).await, "a seed clears it");
    assert!(!resumed(|a| a, None).await);
    harness.shutdown().await;
}

fn is_push(events: &[Arc<Event>], text: &str) -> bool {
    matches!(&*events[0], Event::MessageAppended(m) if m.message.text() == text)
}

fn interrupts(memory: &MemoryJournal) -> usize {
    let records = memory.records();
    records.iter().filter(|r| matches!(&*r.event, Event::AgentInterrupted(_))).count()
}

/// `Session::recv`: "While the inbox is closed, an interrupt before it fails this with
/// `Error::Interrupted`, once the interrupt is journaled, without taking a delivery."
#[tokio::test]
async fn a_wait_on_a_closed_inbox_reports_an_interrupt_made_while_a_dropped_push_settles() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = FaultyJournal::new(&memory, move |_, events| {
        is_push(events, "given up").then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(journal).build();
    let received: Arc<Mutex<Option<Result<String, Error>>>> = Arc::default();
    let (saw, writing) = (received.clone(), gate.clone());
    let runs = policy(move |session: &mut Session| {
        let (saw, writing) = (saw.clone(), writing.clone());
        async move {
            // As under a timeout.
            tokio::select! {
                biased;
                pushed = session.push(Message::user("given up")) => pushed?,
                () = writing.reached() => {}
            }
            let me = session.cx().agent_id();
            session.cx().close_inbox(me)?;
            session.cx().interrupt(me, Some(text_content("stop")))?;
            // The write ends once the wait has begun.
            let release = async {
                tokio::task::yield_now().await;
                writing.open();
            };
            let (result, ()) = tokio::join!(session.recv(), release);
            *saw.lock().unwrap() = Some(result.map(|delivery| delivery.text()));
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let reservation = harness.reserve_inbox();
    harness.endpoint().send(reservation.id(), text_content("queued")).unwrap();
    let agent = Agent::new(provider([]), runs);
    let handle = harness.spawn(agent).inbox(&reservation).execute().await.unwrap();
    tokio::time::timeout(SOON, handle.join()).await.unwrap().unwrap();
    let received = received.lock().unwrap().take().unwrap();
    assert!(matches!(received, Err(Error::Interrupted)), "the wait returned {received:?}");
    assert_eq!(interrupts(&memory), 1);
}

/// `AgentHandle::interrupt`: "Once the work is interrupted, a further interrupt does nothing, so
/// the first note stays." The work ends when "a session call last failed with
/// `Error::Interrupted`", which none has while the interrupt is still being journaled.
#[tokio::test]
async fn a_second_interrupt_made_before_the_first_is_reported_does_nothing() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = FaultyJournal::new(&memory, move |_, events| {
        let interrupts = events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)));
        interrupts.then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(journal).build();
    let started = Gate::new();
    let calling = started.clone();
    let hang = common::tool("hang", move |_, _| {
        let calling = calling.clone();
        async move {
            calling.hold().await;
            unreachable!("it is interrupted")
        }
        .boxed()
    });
    // Answers the note of an interrupt with a new model call.
    let runs = policy(|session: &mut Session| {
        async move {
            let request = session.build_request().await?;
            let stepped = session.step(request, common::ONE).await;
            assert!(matches!(stepped, Err(Error::Interrupted)));
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let steps = [calls("hang", &["c1"]), Step::text("answer to the note")];
    let agent = Agent::new(provider(steps), runs).tool(hang);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    started.reached().await;
    handle.interrupt(Some(text_content("first"))).unwrap();
    gate.reached().await;
    // The user presses stop again: no session call has reported the first yet.
    handle.interrupt(Some(text_content("second"))).unwrap();
    gate.open();
    gate.open();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    let history = common::brief_history(&handle.snapshot().history);
    assert_eq!(joined.map(|m| m.text()).ok().as_deref(), Some("answer to the note"), "{history:?}");
}

/// `AgentHandle::interrupt_delivery`: "If the work that served it has ended, or was interrupted
/// already, this does nothing, so it never reaches work for a later delivery."
#[tokio::test]
async fn interrupting_a_delivery_again_does_not_reach_the_work_for_a_later_one() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let second_taken = Gate::new();
    let taken = second_taken.clone();
    let runs = policy(move |session: &mut Session| {
        let taken = taken.clone();
        async move {
            let first = session.recv().await?;
            session.push(Message::user(first.text())).await?;
            let me = session.cx().agent_id();
            session.cx().interrupt_delivery(me, first.id(), None)?;
            assert!(matches!(session.build_request().await, Err(Error::Interrupted)));
            // The work for the first delivery was interrupted. New work serves the second.
            let second = session.try_recv()?.expect("it is queued");
            session.push(Message::user(second.text())).await?;
            taken.hold().await;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("answer to the second")]), runs);
    let handle = harness.spawn(agent).execute().await.unwrap();
    let me = harness.endpoint();
    let first = me.send(handle.id(), text_content("first")).unwrap();
    me.send(handle.id(), text_content("second")).unwrap();
    second_taken.reached().await;
    handle.interrupt_delivery(first, None).unwrap();
    second_taken.open();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    assert_eq!(
        joined.map(|m| m.text()).map_err(|e| e.to_string()),
        Ok("answer to the second".into())
    );
}

/// `AgentHandle::interrupt`: "if none was [running], the next `Session::call` [...] does [fail]",
/// and it "does nothing while the agent waits for input with its inbox open". This agent waits for
/// nothing: its inbox is closed and drained, and it is at work on its last reply.
#[tokio::test]
async fn an_interrupt_after_the_inbox_was_drained_fails_the_next_call() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let working = Gate::new();
    let works = working.clone();
    let runs = policy(move |session: &mut Session| {
        let works = works.clone();
        async move {
            assert!(matches!(session.recv().await, Err(Error::Closed)));
            works.hold().await;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let agent = Agent::new(provider([Step::text("a last summary")]), runs);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.close_inbox();
    working.reached().await;
    assert!(!harness.live_agents()[0].waiting_for_input);
    handle.interrupt(None).unwrap();
    working.open();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    let joined = joined.map(|m| m.text());
    assert!(matches!(joined, Err(Error::Interrupted)), "the agent finished with {joined:?}");
}
