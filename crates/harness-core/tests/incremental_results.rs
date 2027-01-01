mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use common::ToolLoop;
use common::ToolLoopAt;
use common::UNKNOWN_OUTCOME;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_core::ToolValue;
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_core::render_text;
use harness_core::text_content;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;

struct GatedCalls {
    b_entered: Arc<Notify>,
    b_release: Arc<Notify>,
    c_entered: Arc<AtomicBool>,
}

#[async_trait]
impl DynTool for GatedCalls {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "controlled".into(),
            description: "Return a result, with an explicit gate for b.".into(),
            input_schema: json!({"type":"object", "properties":{"id":{"type":"string"}}, "required":["id"]}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, input: Value, _cx: Cx) -> Result<ToolValue, ToolError> {
        let id = input["id"].as_str().unwrap();
        match id {
            "b" => {
                self.b_entered.notify_one();
                self.b_release.notified().await;
            }
            "c" => self.c_entered.store(true, Ordering::SeqCst),
            _ => {}
        }
        Ok(ToolValue::text(id))
    }
}

fn results(messages: &[Arc<Message>]) -> Vec<(String, String, bool)> {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(Block::as_tool_result)
        .map(|r| (r.id.clone(), render_text(&r.content), r.is_error))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_result_is_durable_while_next_call_is_gated_and_another_is_queued() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let b_entered = Arc::new(Notify::new());
    let b_release = Arc::new(Notify::new());
    let c_entered = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![Step::tool_uses(vec![
        ("a", "controlled", json!({"id":"a"})),
        ("b", "controlled", json!({"id":"b"})),
        ("c", "controlled", json!({"id":"c"})),
    ])]));
    let agent =
        Agent::new(provider, Arc::new(ToolLoopAt(NonZeroUsize::MIN))).tool(Arc::new(GatedCalls {
            b_entered: b_entered.clone(),
            b_release,
            c_entered: c_entered.clone(),
        }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let b_started =
        tokio::time::timeout(Duration::from_secs(2), b_entered.notified()).await.is_ok();

    let mut completed = false;
    let mut appended = false;
    let early = tokio::time::timeout(Duration::from_millis(250), async {
        while !completed || !appended {
            let event = events.recv().await.unwrap();
            if let Event::ToolCallCompleted(done) = event.as_ref() {
                completed |= done.tool_use == "a";
            }
            if let Event::MessageAppended(append) = event.as_ref() {
                appended |= results(std::slice::from_ref(&append.message))
                    == [("a".into(), "a".into(), false)];
            }
        }
    })
    .await
    .is_ok();
    let prefix = harness_testing::transcript(journal.records());
    let prefix_results = results(&prefix);
    let queued = !c_entered.load(Ordering::SeqCst);

    handle.cancel();
    let finished = tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap();
    let history = harness_testing::transcript(journal.records());
    harness.shutdown().await;

    assert!(matches!(finished, Err(Error::Cancelled)));
    assert!(b_started, "b must reach its explicit gate");
    check_tool_pairing(&history).unwrap();
    assert_eq!(results(&history).len(), 3, "every ID is answered once after cancellation");
    assert!(queued, "c cannot run while b holds the only execution slot");
    assert!(early, "a must emit completion and commit its result before b is released");
    assert_eq!(prefix_results, [("a".into(), "a".into(), false)]);
}

#[tokio::test]
async fn resume_preserves_an_out_of_order_partial_result_and_repairs_only_missing_ids() {
    let journal = Arc::new(MemoryJournal::new());
    let id = AgentId::new();
    let messages = [
        Message::user("go"),
        Message::new(
            Role::Assistant,
            ["a", "b", "c"]
                .into_iter()
                .map(|id| {
                    Block::ToolUse(ToolUse {
                        id: id.into(),
                        name: "unused".into(),
                        input: json!({}),
                    })
                })
                .collect(),
        ),
        Message::tool_results(vec![ToolResult {
            id: "b".into(),
            content: text_content("b survived"),
            is_error: false,
            error_kind: None,
        }]),
    ];
    let mut events: Vec<Arc<Event>> = vec![Arc::new(Event::from(AgentSpawned {
        agent: id,
        lineage: Lineage::root(),
        policy: "tool_loop".into(),
        name: None,
        resumed: false,
        after: None,
        tool_use: None,
        lifetime: None,
    }))];
    events.extend(messages.into_iter().map(|message| {
        Arc::new(Event::from(MessageAppended {
            agent: id,
            message: Arc::new(message),
            usage: None,
            stop: None,
            counted: false,
        }))
    }));
    journal.append(&events).await.unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("resumed")]));
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness
        .resume(id, Agent::new(provider.clone(), Arc::new(ToolLoop)))
        .execute()
        .await
        .unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "resumed");
    let requests = provider.requests();
    check_tool_pairing(&requests[0].messages).unwrap();
    assert_eq!(
        results(&requests[0].messages),
        [
            ("b".into(), "b survived".into(), false),
            ("a".into(), UNKNOWN_OUTCOME.into(), true),
            ("c".into(), UNKNOWN_OUTCOME.into(), true),
        ]
    );
    let history = harness_testing::transcript(journal.records());
    assert_eq!(results(&history), results(&requests[0].messages));
    harness.shutdown().await;
}

struct AfterTerminal {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Middleware<ToolCall> for AfterTerminal {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        next.run(req).await?;
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolValue::text("middleware output"))
    }
}

#[tokio::test]
async fn result_waits_for_outer_middleware_and_persists_its_output() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_use("a", "echo", json!({"text":"native output"})),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(EchoTool))
        .layer_tool(Arc::new(AfterTerminal { entered: entered.clone(), release: release.clone() }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let reached = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.is_ok();
    let before = results(&harness_testing::transcript(journal.records()));
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap();
    harness.shutdown().await;
    assert!(reached);
    assert!(before.is_empty(), "a native return is not completion of the middleware chain");
    assert_eq!(
        results(&harness_testing::transcript(journal.records())),
        [("a".into(), "middleware output".into(), false)]
    );
    assert_eq!(results(&provider.requests()[1].messages), results(&handle.snapshot().history));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reversed_completions_are_appended_once_in_observed_completion_order() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![
            ("a", "controlled", json!({"id":"b"})),
            ("b", "controlled", json!({"id":"a"})),
        ]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoopAt(NonZeroUsize::new(2).unwrap())))
        .tool(Arc::new(GatedCalls {
            b_entered: entered.clone(),
            b_release: release.clone(),
            c_entered: Arc::new(AtomicBool::new(false)),
        }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let reached = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.is_ok();
    let early = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if matches!(event.as_ref(), Event::MessageAppended(m) if {
                results(std::slice::from_ref(&m.message)) == [("b".into(), "a".into(), false)]
            }) {
                break;
            }
        }
    })
    .await
    .is_ok();
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap();
    harness.shutdown().await;
    assert!(reached && early);
    let history = harness_testing::transcript(journal.records());
    check_tool_pairing(&history).unwrap();
    assert_eq!(
        results(&history),
        [("b".into(), "a".into(), false), ("a".into(), "b".into(), false)]
    );
    assert_eq!(results(&provider.requests()[1].messages), results(&history));
    for message in history.iter().filter(|m| m.role == Role::Tool) {
        assert_eq!(message.content.len(), 1);
    }
}

struct FailWith(Error);

#[async_trait]
impl Middleware<ToolCall> for FailWith {
    async fn handle(
        &self,
        _invoke: ToolCallReq,
        _next: Next<ToolCall>,
    ) -> Result<ToolValue, ToolError> {
        Err(self.0.clone().into())
    }
}

#[tokio::test]
async fn a_tools_journal_or_shutdown_error_is_its_result_while_the_agents_journal_is_healthy() {
    for error in [Error::Journal("a sub-agent's journal failed".into()), Error::ShutDown] {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let provider = Arc::new(ScriptedProvider::new([
            Step::tool_uses(vec![("a", "unused", json!({}))]),
            Step::text("continued"),
        ]));
        let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
            .layer_tool(Arc::new(FailWith(error.clone())));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "continued");
        harness.shutdown().await;
        let history = harness_testing::transcript(journal.records());
        assert_eq!(results(&history), [("a".into(), error.to_string(), true)]);
    }
}

struct FailingToolAppend {
    inner: Arc<MemoryJournal>,
    failed: AtomicBool,
    entered: Notify,
}

#[async_trait]
impl Journal for FailingToolAppend {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        if events.iter().any(|event| {
            matches!(event.as_ref(), Event::MessageAppended(m) if m.message.role == Role::Tool)
        }) && !self.failed.swap(true, Ordering::SeqCst)
        {
            self.entered.notify_one();
            return Err(Error::Journal("tool append failed".into()));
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

struct Pending;

#[async_trait]
impl DynTool for Pending {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "pending".into(),
            description: "Never returns.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> Result<ToolValue, ToolError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_failed_result_append_aborts_the_other_calls_and_fails_the_agent() {
    let journal = Arc::new(FailingToolAppend {
        inner: Arc::new(MemoryJournal::new()),
        failed: AtomicBool::new(false),
        entered: Notify::new(),
    });
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("a", "echo", json!({"text":"a"})), ("b", "pending", json!({}))]),
        Step::text("must not continue"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(Pending));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let failure =
        tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap_err();
    harness.shutdown().await;
    assert!(matches!(&failure, Error::Journal(m) if m.contains("tool append failed")));
    assert_eq!(provider.calls(), 1);
    assert!(
        results(&harness_testing::transcript(journal.inner.records())).is_empty(),
        "the poisoned session writes nothing more"
    );
}

struct HeldToolAppend {
    inner: Arc<MemoryJournal>,
    held: AtomicBool,
    entered: Notify,
    release: Notify,
    fail_after_commit: bool,
}

#[async_trait]
impl Journal for HeldToolAppend {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.inner.append(events).await?;
        if events.iter().any(|event| {
            matches!(event.as_ref(), Event::MessageAppended(m) if m.message.role == Role::Tool)
        }) && !self.held.swap(true, Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.notified().await;
            if self.fail_after_commit {
                return Err(Error::Journal("commit outcome uncertain".into()));
            }
        }
        Ok(())
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

struct ReleaseAppend(Arc<HeldToolAppend>);

impl Drop for ReleaseAppend {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

fn two_echoes() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![
            ("a", "echo", json!({"text":"a"})),
            ("b", "echo", json!({"text":"b"})),
        ]),
        Step::text("done"),
    ]))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_is_reported_started_when_its_chain_starts() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![
            ("a", "gated", json!({"label":"slow"})),
            ("b", "echo", json!({"text":"b"})),
        ]),
        Step::text("done"),
    ]));
    let gated = Arc::new(Gated::default());
    let agent = Agent::new(provider, Arc::new(ToolLoopAt(NonZeroUsize::MIN)))
        .tool(gated.clone())
        .tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(next_started(&mut events).await, "a");
    let waited = tokio::time::timeout(Duration::from_millis(20), next_started(&mut events)).await;
    assert!(waited.is_err(), "`b` waits for `a`");
    gated.release.notify_one();
    assert_eq!(next_started(&mut events).await, "b");
    handle.join().await.unwrap();
    harness.shutdown().await;
}

async fn next_started(events: &mut harness_core::Events) -> String {
    loop {
        if let Event::ToolCallStarted(started) = events.recv().await.unwrap().as_ref() {
            return started.tool_use.clone();
        }
    }
}

async fn held_result_append_survives_stop(shutdown: bool) {
    let journal = Arc::new(HeldToolAppend {
        inner: Arc::new(MemoryJournal::new()),
        held: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
        fail_after_commit: false,
    });
    let _release = ReleaseAppend(journal.clone());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("a", "echo", json!({"text":"a"})), ("b", "pending", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(Pending));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let reached =
        tokio::time::timeout(Duration::from_secs(2), journal.entered.notified()).await.is_ok();
    let waited;
    if shutdown {
        let mut stop = Box::pin(harness.shutdown());
        waited = tokio::time::timeout(Duration::from_millis(25), &mut stop).await.is_err();
        journal.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), stop).await.unwrap();
    } else {
        handle.cancel();
        waited = tokio::time::timeout(Duration::from_millis(25), handle.join()).await.is_err();
        journal.release.notify_one();
    }
    let failure =
        tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap_err();
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await.unwrap();
    assert!(reached && waited, "admitted result append must settle before stop completes");
    assert!(matches!((&failure, shutdown), (Error::ShutDown, true) | (Error::Cancelled, false)));
    let history = harness_testing::transcript(journal.inner.records());
    check_tool_pairing(&history).unwrap();
    assert_eq!(
        results(&history),
        [
            ("a".into(), "echoed: a".into(), false),
            ("b".into(), if shutdown { UNKNOWN_OUTCOME.into() } else { "cancelled".into() }, true)
        ]
    );
    assert_eq!(provider.calls(), 1);
    assert_eq!(results(&handle.snapshot().history), results(&history));
}

#[tokio::test]
async fn cancellation_waits_for_the_admitted_result_append() {
    held_result_append_survives_stop(false).await;
}

#[tokio::test]
async fn shutdown_waits_for_the_admitted_result_append_and_preserves_success() {
    held_result_append_survives_stop(true).await;
}

#[tokio::test]
async fn uncertain_committed_result_is_preserved_by_resume_without_retry() {
    let journal = Arc::new(HeldToolAppend {
        inner: Arc::new(MemoryJournal::new()),
        held: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
        fail_after_commit: true,
    });
    let _release = ReleaseAppend(journal.clone());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness
        .spawn(
            Agent::new(two_echoes(), Arc::new(ToolLoopAt(NonZeroUsize::MIN)))
                .tool(Arc::new(EchoTool)),
        )
        .prompt("go")
        .execute()
        .await
        .unwrap();
    let reached =
        tokio::time::timeout(Duration::from_secs(2), journal.entered.notified()).await.is_ok();
    journal.release.notify_one();
    let failure =
        tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap_err();
    let before = results(&harness_testing::transcript(journal.inner.records()));
    let provider = Arc::new(ScriptedProvider::new([Step::text("resumed")]));
    let resumed = harness
        .resume(handle.id(), Agent::new(provider.clone(), Arc::new(ToolLoop)))
        .execute()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), resumed.join()).await.unwrap().unwrap();
    harness.shutdown().await;
    assert!(reached);
    assert!(matches!(failure, Error::Journal(_)));
    assert_eq!(before, [("a".into(), "echoed: a".into(), false)]);
    assert_eq!(
        results(&provider.requests()[0].messages),
        [("a".into(), "echoed: a".into(), false), ("b".into(), UNKNOWN_OUTCOME.into(), true)]
    );
}

/// Returns once the agent is cancelled, as a tool would whose sub-agent the shutdown stopped.
struct StoppedByShutdown;

#[async_trait]
impl DynTool for StoppedByShutdown {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stopped".into(),
            description: "Fail with ShutDown once cancelled.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        cx.cancel_token().cancelled().await;
        Err(Error::ShutDown.into())
    }
}

#[tokio::test]
async fn a_tool_stopped_by_shutdown_reads_unknown_outcome_even_if_it_returned_first() {
    let journal = Arc::new(HeldToolAppend {
        inner: Arc::new(MemoryJournal::new()),
        held: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
        fail_after_commit: false,
    });
    let _release = ReleaseAppend(journal.clone());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new([Step::tool_uses(vec![
        ("a", "echo", json!({"text":"a"})),
        ("b", "stopped", json!({})),
    ])]));
    let agent = Agent::new(provider, Arc::new(ToolLoopAt(NonZeroUsize::new(2).unwrap())))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(StoppedByShutdown));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), journal.entered.notified()).await.unwrap();
    // Shutdown stops `b` while `a`'s result is still being journaled, so `b` returns first.
    let mut stop = Box::pin(harness.shutdown());
    assert!(tokio::time::timeout(Duration::from_millis(25), &mut stop).await.is_err());
    journal.release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), stop).await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));
    assert_eq!(
        results(&harness_testing::transcript(journal.inner.records())),
        [("a".into(), "echoed: a".into(), false), ("b".into(), UNKNOWN_OUTCOME.into(), true)]
    );
}

/// Counts calls in flight and their peak, and waits for `release` before returning.
#[derive(Default)]
struct Gated {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    calls: std::sync::Mutex<Vec<String>>,
    release: Notify,
}

#[async_trait]
impl DynTool for Gated {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gated".into(),
            description: "Wait to be released.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, _cx: Cx) -> Result<ToolValue, ToolError> {
        let label = input["label"].as_str().unwrap_or_default().to_string();
        self.calls.lock().unwrap().push(label.clone());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        if label != "fast" {
            self.release.notified().await;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ToolValue::text(label))
    }
}

#[tokio::test]
async fn no_more_calls_run_at_once_than_the_concurrency_limit() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let gated = Arc::new(Gated::default());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![
            ("c1", "gated", json!({"label":"one"})),
            ("c2", "gated", json!({"label":"two"})),
            ("c3", "gated", json!({"label":"three"})),
        ]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoopAt(NonZeroUsize::new(2).unwrap())))
        .tool(gated.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    while gated.calls.lock().unwrap().len() < 2 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(gated.calls.lock().unwrap().len(), 2, "a third call started early");
    for _ in 0..3 {
        gated.release.notify_one();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(handle.join().await.unwrap().text(), "done");
    harness.shutdown().await;
    assert_eq!(gated.peak.load(Ordering::SeqCst), 2);
    assert_eq!(gated.calls.lock().unwrap().len(), 3);
}

/// Drops its dispatch once the fast call's result is in, then calls the model again.
struct DropsDispatch;

#[async_trait]
impl harness_core::Policy for DropsDispatch {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "DropsDispatch".into()
    }

    async fn run(&self, session: &mut harness_core::Session) -> Result<Arc<harness_core::Message>> {
        let request = session.build_request().await?;
        session.call(request).await?;
        let first = tokio::time::timeout(
            Duration::from_millis(50),
            session.dispatch(NonZeroUsize::new(16).unwrap()),
        )
        .await;
        assert!(first.is_err(), "the slow call holds the first dispatch");
        assert_eq!(session.unanswered_tool_uses().len(), 2, "no operation has returned since");
        let request = session.build_request().await?;
        Ok(session.call(request).await?.message)
    }
}

#[tokio::test]
async fn a_dispatch_dropped_between_results_keeps_them_and_answers_the_rest() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let gated = Arc::new(Gated::default());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![
            ("c1", "gated", json!({"label":"fast"})),
            ("c2", "gated", json!({"label":"slow"})),
        ]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(DropsDispatch)).tool(gated.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    harness.shutdown().await;
    let mut calls = gated.calls.lock().unwrap().clone();
    // They start at the same time.
    calls.sort_unstable();
    assert_eq!(calls, ["fast", "slow"]);
    let history = &provider.requests()[1].messages;
    check_tool_pairing(history).unwrap();
    assert_eq!(
        results(history),
        [("c1".into(), "fast".into(), false), ("c2".into(), "cancelled".into(), true)]
    );
}
