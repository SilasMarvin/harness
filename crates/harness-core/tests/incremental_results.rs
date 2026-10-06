mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use common::ToolLoop;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::MessageAppended;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::RuntimeConfig;
use harness_core::Session;
use harness_core::Tool;
use harness_core::ToolCall;
use harness_core::ToolCallCompleted;
use harness_core::ToolInvoke;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::text_content;
use harness_core::text_of;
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
impl Tool for GatedCalls {
    fn name(&self) -> &str {
        "controlled"
    }

    fn description(&self) -> &str {
        "Return a result, with an explicit gate for b."
    }

    fn schema(&self) -> Value {
        json!({"type":"object", "properties":{"id":{"type":"string"}}, "required":["id"]})
    }

    async fn call(&self, input: Value, _cx: Cx) -> Result<Content> {
        let id = input["id"].as_str().unwrap();
        match id {
            "b" => {
                self.b_entered.notify_one();
                self.b_release.notified().await;
            }
            "c" => self.c_entered.store(true, Ordering::SeqCst),
            _ => {}
        }
        Ok(text_content(id))
    }
}

fn results(messages: &[Arc<Message>]) -> Vec<(String, String, bool)> {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        .map(|r| (r.id.clone(), text_of(&r.content), r.is_error))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_result_is_durable_while_next_call_is_gated_and_another_is_queued() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder()
        .journal(journal.clone())
        .config(RuntimeConfig { max_tool_concurrency: NonZeroUsize::MIN, ..Default::default() })
        .build();
    let mut events = harness.subscribe();
    let b_entered = Arc::new(Notify::new());
    let b_release = Arc::new(Notify::new());
    let c_entered = Arc::new(AtomicBool::new(false));
    let provider = ScriptedProvider::new(vec![Step::tool_calls(vec![
        ("a", "controlled", json!({"id":"a"})),
        ("b", "controlled", json!({"id":"b"})),
        ("c", "controlled", json!({"id":"c"})),
    ])]);
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(GatedCalls {
        b_entered: b_entered.clone(),
        b_release,
        c_entered: c_entered.clone(),
    }));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let b_started =
        tokio::time::timeout(Duration::from_secs(2), b_entered.notified()).await.is_ok();

    let mut completed = false;
    let mut appended = false;
    let early = tokio::time::timeout(Duration::from_millis(250), async {
        while !completed || !appended {
            let event = events.recv().await.unwrap();
            if let Some(done) = event.as_any().downcast_ref::<ToolCallCompleted>() {
                completed |= done.tool_use == "a";
            }
            if let Some(append) = event.as_any().downcast_ref::<MessageAppended>() {
                appended |= results(std::slice::from_ref(&append.message))
                    == [("a".into(), "a".into(), false)];
            }
        }
    })
    .await
    .is_ok();
    let prefix = harness_core::project(journal.records());
    let prefix_results = results(&prefix);
    let queued = !c_entered.load(Ordering::SeqCst);

    handle.cancel();
    let finished = tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap();
    let history = harness_core::project(journal.records());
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
    let journal = MemoryJournal::new();
    let id = AgentId::new();
    let messages = [
        Message::user("go"),
        Message::new(
            Role::Assistant,
            ["a", "b", "c"]
                .into_iter()
                .map(|id| {
                    Box::new(ToolUse { id: id.into(), name: "unused".into(), input: json!({}) })
                        as Box<dyn harness_core::Block>
                })
                .collect(),
        ),
        Message::tool_results(vec![Box::new(ToolResult {
            id: "b".into(),
            content: text_content("b survived"),
            is_error: false,
        })]),
    ];
    let mut events: Vec<Arc<dyn Event>> = vec![Arc::new(AgentSpawned {
        agent: id,
        lineage: Lineage::root(),
        policy: "tool_loop".into(),
        resumed: false,
        tool_use: None,
    })];
    events.extend(messages.into_iter().map(|message| {
        Arc::new(MessageAppended { agent: id, message: Arc::new(message), usage: None, stop: None })
            as Arc<dyn Event>
    }));
    journal.append(&events).await.unwrap();
    let provider = ScriptedProvider::new(vec![Step::text("resumed")]);
    let harness = Harness::builder().journal(journal.clone()).build();
    let mut handle = harness
        .spawn(Agent::new(provider.clone(), Arc::new(ToolLoop)))
        .resume_from(id)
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
            ("a".into(), "interrupted".into(), true),
            ("c".into(), "interrupted".into(), true),
        ]
    );
    let history = harness_core::project(journal.records());
    assert_eq!(results(&history), results(&requests[0].messages));
    harness.shutdown().await;
}

struct AfterTerminal {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Middleware<ToolCall> for AfterTerminal {
    async fn handle(&self, invoke: ToolInvoke, next: Next<ToolCall>) -> Result<Content> {
        next.run(invoke).await?;
        self.entered.notify_one();
        self.release.notified().await;
        Ok(text_content("middleware output"))
    }
}

#[tokio::test]
async fn result_waits_for_outer_middleware_and_persists_its_output() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = ScriptedProvider::new([
        Step::tool_call("a", "echo", json!({"text":"native output"})),
        Step::text("done"),
    ]);
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(EchoTool))
        .layer_tool(Arc::new(AfterTerminal { entered: entered.clone(), release: release.clone() }));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let reached = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.is_ok();
    let before = results(&harness_core::project(journal.records()));
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap();
    harness.shutdown().await;
    assert!(reached);
    assert!(before.is_empty(), "a native return is not completion of the middleware chain");
    assert_eq!(
        results(&harness_core::project(journal.records())),
        [("a".into(), "middleware output".into(), false)]
    );
    assert_eq!(results(&provider.requests()[1].messages), results(&handle.snapshot().messages));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reversed_completions_are_appended_once_in_observed_completion_order() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder()
        .journal(journal.clone())
        .config(RuntimeConfig {
            max_tool_concurrency: NonZeroUsize::new(2).unwrap(),
            ..Default::default()
        })
        .build();
    let mut events = harness.subscribe();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = ScriptedProvider::new([
        Step::tool_calls(vec![
            ("a", "controlled", json!({"id":"b"})),
            ("b", "controlled", json!({"id":"a"})),
        ]),
        Step::text("done"),
    ]);
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(GatedCalls {
        b_entered: entered.clone(),
        b_release: release.clone(),
        c_entered: Arc::new(AtomicBool::new(false)),
    }));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let reached = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await.is_ok();
    let early = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.as_any().downcast_ref::<MessageAppended>().is_some_and(|m| {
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
    let history = harness_core::project(journal.records());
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

struct FatalTool(Error);

#[async_trait]
impl Middleware<ToolCall> for FatalTool {
    async fn handle(&self, _invoke: ToolInvoke, _next: Next<ToolCall>) -> Result<Content> {
        Err(self.0.clone())
    }
}

async fn fatal_tool_stops_dispatch(error: Error) {
    let journal = MemoryJournal::new();
    let harness = Harness::builder()
        .journal(journal.clone())
        .config(RuntimeConfig { max_tool_concurrency: NonZeroUsize::MIN, ..Default::default() })
        .build();
    let provider = ScriptedProvider::new([
        Step::tool_calls(vec![("a", "unused", json!({})), ("b", "unused", json!({}))]),
        Step::text("must not continue"),
    ]);
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .layer_tool(Arc::new(FatalTool(error.clone())));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let failure =
        tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap_err();
    harness.shutdown().await;
    assert!(matches!(
        (&error, &failure),
        (Error::Journal(_), Error::Journal(_)) | (Error::ShutDown, Error::ShutDown)
    ));
    assert_eq!(provider.calls(), 1);
    let history = harness_core::project(journal.records());
    check_tool_pairing(&history).unwrap();
    assert_eq!(
        results(&history),
        [("a".into(), error.to_string(), true), ("b".into(), "interrupted".into(), true)]
    );
}

#[tokio::test]
async fn journal_error_from_tool_middleware_stops_the_agent() {
    fatal_tool_stops_dispatch(Error::Journal("tool record failed".into())).await;
}

#[tokio::test]
async fn shutdown_error_from_tool_middleware_stops_the_agent() {
    fatal_tool_stops_dispatch(Error::ShutDown).await;
}

struct FailingToolAppend {
    inner: Arc<MemoryJournal>,
    failed: AtomicBool,
    entered: Notify,
}

#[async_trait]
impl Journal for FailingToolAppend {
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<()> {
        if events.iter().any(|event| {
            event
                .as_any()
                .downcast_ref::<MessageAppended>()
                .is_some_and(|m| m.message.role == Role::Tool)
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

struct OwnedChild {
    ready: Arc<Notify>,
    cancelled: Arc<Notify>,
    release: Arc<Notify>,
    fatal: bool,
}

#[async_trait]
impl Policy for OwnedChild {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        self.ready.notify_one();
        session.cx().cancel_token().cancelled().await;
        self.cancelled.notify_one();
        self.release.notified().await;
        if self.fatal {
            Err(Error::Journal("child settlement failed".into()))
        } else {
            Err(Error::Cancelled)
        }
    }
}

struct SpawnOwned(Arc<OwnedChild>);

#[async_trait]
impl Tool for SpawnOwned {
    fn name(&self) -> &str {
        "owned"
    }
    fn description(&self) -> &str {
        "Own a waiting child."
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, _input: Value, cx: Cx) -> Result<Content> {
        let owner = cx.owned_agents(1);
        let cx = cx.with_invocation_extension(owner);
        let handle =
            cx.spawn(Agent::new(ScriptedProvider::new([]), self.0.clone())).execute().await?;
        drop(handle);
        std::future::pending().await
    }
}

struct AfterChildReady(Arc<Notify>);

#[async_trait]
impl Middleware<ToolCall> for AfterChildReady {
    async fn handle(&self, invoke: ToolInvoke, next: Next<ToolCall>) -> Result<Content> {
        if invoke.id() == "a" {
            self.0.notified().await;
        }
        next.run(invoke).await
    }
}

async fn failed_append_settles_child(fatal: bool) {
    let journal = Arc::new(FailingToolAppend {
        inner: MemoryJournal::new(),
        failed: AtomicBool::new(false),
        entered: Notify::new(),
    });
    let harness = Harness::builder()
        .journal(journal.clone())
        .config(RuntimeConfig {
            max_tool_concurrency: NonZeroUsize::new(2).unwrap(),
            ..Default::default()
        })
        .build();
    let child = Arc::new(OwnedChild {
        ready: Arc::new(Notify::new()),
        cancelled: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        fatal,
    });
    let provider = ScriptedProvider::new([
        Step::tool_calls(vec![("a", "echo", json!({"text":"a"})), ("b", "owned", json!({}))]),
        Step::text("must not continue"),
    ]);
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(SpawnOwned(child.clone())))
        .layer_tool(Arc::new(AfterChildReady(child.ready.clone())));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let parent = handle.id();
    let append_failed =
        tokio::time::timeout(Duration::from_secs(2), journal.entered.notified()).await.is_ok();
    let settling =
        tokio::time::timeout(Duration::from_secs(2), child.cancelled.notified()).await.is_ok();
    let premature = tokio::time::timeout(Duration::from_millis(25), handle.join()).await;
    let waited = premature.is_err();
    child.release.notify_one();
    handle.cancel();
    let failure = match premature {
        Ok(result) => result.unwrap_err(),
        Err(_) => {
            tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap_err()
        }
    };
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await.unwrap();
    assert!(
        append_failed && settling && waited,
        "append failure must drain tasks and await owned cleanup"
    );
    assert!(matches!(failure, Error::Journal(_)));
    let message = failure.to_string();
    assert!(message.contains("tool append failed"));
    if fatal {
        assert!(message.contains("child settlement failed"));
    }
    assert_eq!(provider.calls(), 1);
    let records = journal.inner.records();
    let finished: Vec<_> =
        records.iter().filter_map(|r| r.event.as_any().downcast_ref::<AgentFinished>()).collect();
    assert_eq!(finished.len(), 2);
    assert_ne!(finished[0].agent, parent, "child settlement precedes parent finish");
    assert_eq!(finished[1].agent, parent);
    assert!(
        results(&harness_core::project(records)).is_empty(),
        "uncertain writes cannot be retried by the poisoned session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_result_append_aborts_drains_and_waits_for_owned_children() {
    failed_append_settles_child(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_result_append_preserves_a_fatal_owned_child_settlement_error() {
    failed_append_settles_child(true).await;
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
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<()> {
        self.inner.append(events).await?;
        if events.iter().any(|event| {
            event
                .as_any()
                .downcast_ref::<MessageAppended>()
                .is_some_and(|m| m.message.role == Role::Tool)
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
    ScriptedProvider::new([
        Step::tool_calls(vec![
            ("a", "echo", json!({"text":"a"})),
            ("b", "echo", json!({"text":"b"})),
        ]),
        Step::text("done"),
    ])
}

async fn held_result_append_survives_stop(shutdown: bool) {
    let journal = Arc::new(HeldToolAppend {
        inner: MemoryJournal::new(),
        held: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
        fail_after_commit: false,
    });
    let _release = ReleaseAppend(journal.clone());
    let harness = Harness::builder()
        .journal(journal.clone())
        .config(RuntimeConfig { max_tool_concurrency: NonZeroUsize::MIN, ..Default::default() })
        .build();
    let provider = two_echoes();
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(EchoTool));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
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
    let history = harness_core::project(journal.inner.records());
    check_tool_pairing(&history).unwrap();
    assert_eq!(
        results(&history),
        [
            ("a".into(), "echoed: a".into(), false),
            ("b".into(), if shutdown { "interrupted".into() } else { "cancelled".into() }, true)
        ]
    );
    assert_eq!(provider.calls(), 1);
    assert_eq!(results(&handle.snapshot().messages), results(&history));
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
        inner: MemoryJournal::new(),
        held: AtomicBool::new(false),
        entered: Notify::new(),
        release: Notify::new(),
        fail_after_commit: true,
    });
    let _release = ReleaseAppend(journal.clone());
    let harness = Harness::builder()
        .journal(journal.clone())
        .config(RuntimeConfig { max_tool_concurrency: NonZeroUsize::MIN, ..Default::default() })
        .build();
    let mut handle = harness
        .spawn(Agent::new(two_echoes(), Arc::new(ToolLoop)).tool(Arc::new(EchoTool)))
        .prompt("go")
        .execute()
        .await
        .unwrap();
    let reached =
        tokio::time::timeout(Duration::from_secs(2), journal.entered.notified()).await.is_ok();
    journal.release.notify_one();
    let failure =
        tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap().unwrap_err();
    let before = results(&harness_core::project(journal.inner.records()));
    let provider = ScriptedProvider::new([Step::text("resumed")]);
    let mut resumed = harness
        .spawn(Agent::new(provider.clone(), Arc::new(ToolLoop)))
        .resume_from(handle.id())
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
        [("a".into(), "echoed: a".into(), false), ("b".into(), "interrupted".into(), true)]
    );
}
