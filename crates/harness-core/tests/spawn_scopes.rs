//! Sub-agents spawned during a call end with the call; an agent finishes after its sub-agents.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::ToolLoop;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::NoopJournal;
use harness_core::middleware::*;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::transcript;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;

/// Runs until cancelled, then takes a moment to stop, so a parent that does not wait for it
/// finishes first.
struct Linger(Arc<Notify>);

#[async_trait]
impl Policy for Linger {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Linger".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        self.0.notify_one();
        session.cx().cancel_token().cancelled().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        Err(Error::Cancelled)
    }
}

fn linger(started: &Arc<Notify>) -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Linger(started.clone())))
}

/// Spawns a lingering sub-agent and returns without joining it, then optionally never returns.
struct SpawnTool {
    started: Arc<Notify>,
    detached: bool,
    hang: bool,
    spawned: Arc<Mutex<Option<AgentId>>>,
}

impl SpawnTool {
    fn new(detached: bool, hang: bool) -> Self {
        Self {
            started: Arc::new(Notify::new()),
            detached,
            hang,
            spawned: Arc::new(Mutex::new(None)),
        }
    }
}

#[async_trait]
impl DynTool for SpawnTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn".into(),
            description: "Spawn a sub-agent.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let lifetime = if self.detached { Lifetime::Detached } else { Lifetime::Call };
        let handle = cx.spawn(linger(&self.started), lifetime).execute().await?;
        *self.spawned.lock().unwrap() = Some(handle.id());
        if self.hang {
            std::future::pending::<()>().await;
        }
        Ok(ToolValue::text("spawned"))
    }
}

/// The sequence number of `agent`'s `AgentFinished`.
fn finished_at(records: &[Record], agent: AgentId) -> Option<u64> {
    records.iter().find_map(|r| match &*r.event {
        Event::AgentFinished(f) if f.agent == agent => Some(r.seq),
        _ => None,
    })
}

/// The sequence number of the first message `agent` appended with `role` after its spawn seed.
fn appended_at(records: &[Record], agent: AgentId, role: Role) -> u64 {
    records
        .iter()
        .find_map(|r| match &*r.event {
            Event::MessageAppended(m) if m.agent == agent && m.message.role == role => Some(r.seq),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn a_calls_sub_agents_are_cancelled_and_waited_for_before_its_result_is_appended() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let tool = Arc::new(SpawnTool::new(false, false));
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "spawn", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(tool.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    harness.shutdown().await;

    let records = journal.records();
    let child = tool.spawned.lock().unwrap().unwrap();
    let child_finished = finished_at(&records, child).expect("the child finished");
    assert!(child_finished < appended_at(&records, handle.id(), Role::Tool));
    let finish = records.iter().find_map(|r| match &*r.event {
        Event::AgentFinished(e) => Some(e),
        _ => None,
    });
    assert_eq!(finish.unwrap().cancel_cause, Some(CancelCause::Cancelled));
}

#[tokio::test]
async fn a_detached_sub_agent_outlives_the_call_and_its_parent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let tool = Arc::new(SpawnTool::new(true, false));
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "spawn", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(tool.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();

    let child = tool.spawned.lock().unwrap().unwrap();
    assert!(finished_at(&journal.records(), handle.id()).is_some());
    assert!(finished_at(&journal.records(), child).is_none(), "the detached child still runs");
    harness.shutdown().await;
    assert!(finished_at(&journal.records(), child).is_some());
}

#[tokio::test]
async fn a_stopped_calls_sub_agents_finish_before_its_cancelled_result() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let tool = Arc::new(SpawnTool::new(false, true));
    let provider =
        Arc::new(ScriptedProvider::new([Step::tool_uses(vec![("c1", "spawn", json!({}))])]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(tool.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), tool.started.notified()).await.unwrap();
    handle.cancel();
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    harness.shutdown().await;

    let records = journal.records();
    let child = tool.spawned.lock().unwrap().unwrap();
    let child_finished = finished_at(&records, child).unwrap();
    assert!(child_finished < appended_at(&records, handle.id(), Role::Tool));
    let history = transcript(records);
    let result = history.last().unwrap().content[0].as_tool_result();
    assert_eq!(render_text(&result.unwrap().content), "cancelled");
}

/// Once cancelled, says so and takes a while to stop.
struct SlowStop(Arc<Notify>);

#[async_trait]
impl Policy for SlowStop {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SlowStop".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        self.0.notify_one();
        tokio::time::sleep(Duration::from_millis(200)).await;
        Err(Error::Cancelled)
    }
}

/// Spawns a slow-stopping sub-agent and returns.
struct SpawnSlowStop(Arc<Notify>);

#[async_trait]
impl DynTool for SpawnSlowStop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn".into(),
            description: "Spawn a sub-agent.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let child =
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(SlowStop(self.0.clone())));
        cx.spawn(child, Lifetime::Call).execute().await?;
        Ok(ToolValue::text("committed"))
    }
}

#[tokio::test]
async fn a_call_that_returned_keeps_its_result_when_cancelled_while_its_sub_agents_stop() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let stopping = Arc::new(Notify::new());
    let provider =
        Arc::new(ScriptedProvider::new([Step::tool_uses(vec![("c1", "spawn", json!({}))])]));
    let agent =
        Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(SpawnSlowStop(stopping.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), stopping.notified()).await.unwrap();
    handle.cancel();
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    harness.shutdown().await;

    let history = transcript(journal.records());
    let result = history.last().unwrap().content[0].as_tool_result();
    assert_eq!(render_text(&result.unwrap().content), "committed");
}

/// Dispatches under a timeout that expires while the call is still running, then waits for the
/// call's sub-agent to be cancelled.
struct RaceDispatch {
    cancelled: Arc<Notify>,
}

#[async_trait]
impl Policy for RaceDispatch {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RaceDispatch".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.call(request).await?;
        let raced = tokio::time::timeout(
            Duration::from_millis(50),
            session.dispatch(NonZeroUsize::new(16).unwrap()),
        )
        .await;
        assert!(raced.is_err(), "the call never returns");
        let cancelled = tokio::time::timeout(Duration::from_secs(2), self.cancelled.notified());
        assert!(cancelled.await.is_ok(), "dropping dispatch cancels the call's sub-agent");
        Ok(Arc::new(Message::assistant("raced")))
    }
}

/// Signals once cancelled, then stops.
struct NoticeCancel(Arc<Notify>);

#[async_trait]
impl Policy for NoticeCancel {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "NoticeCancel".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        self.0.notify_one();
        tokio::time::sleep(Duration::from_millis(20)).await;
        Err(Error::Cancelled)
    }
}

#[tokio::test]
async fn dropping_dispatch_cancels_its_calls_sub_agents_and_the_agent_finishes_after_them() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let cancelled = Arc::new(Notify::new());
    let tool = Arc::new(SpawnTool::new(false, true));
    let spawn_noticing =
        Arc::new(SpawnNoticing { cancelled: cancelled.clone(), inner: tool.clone() });
    let provider =
        Arc::new(ScriptedProvider::new([Step::tool_uses(vec![("c1", "spawn", json!({}))])]));
    let agent = Agent::new(provider, Arc::new(RaceDispatch { cancelled })).tool(spawn_noticing);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "raced");
    harness.shutdown().await;

    let records = journal.records();
    let child = tool.spawned.lock().unwrap().unwrap();
    assert!(finished_at(&records, child).unwrap() < finished_at(&records, handle.id()).unwrap());
}

/// [`SpawnTool`] whose sub-agent signals its cancel.
struct SpawnNoticing {
    cancelled: Arc<Notify>,
    inner: Arc<SpawnTool>,
}

#[async_trait]
impl DynTool for SpawnNoticing {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn".into(),
            description: "Spawn a sub-agent.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let agent = Agent::new(
            Arc::new(ScriptedProvider::new([])),
            Arc::new(NoticeCancel(self.cancelled.clone())),
        );
        let handle = cx.spawn(agent, Lifetime::Call).execute().await?;
        *self.inner.spawned.lock().unwrap() = Some(handle.id());
        std::future::pending().await
    }
}

/// Spawns a lingering sub-agent and finishes without joining it.
struct SpawnAndFinish(Arc<Notify>);

#[async_trait]
impl Policy for SpawnAndFinish {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SpawnAndFinish".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let handle = session.cx().spawn(linger(&self.0), Lifetime::Agent).execute().await?;
        Ok(Arc::new(Message::assistant(handle.id().to_string())))
    }
}

/// Spawns a sub-agent through its own `Cx` with [`Lifetime::Call`] and returns the result.
struct SpawnForNoCall;

#[async_trait]
impl Policy for SpawnForNoCall {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SpawnForNoCall".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let spawned = session.cx().spawn(linger(&Arc::new(Notify::new())), Lifetime::Call);
        spawned.execute().await?;
        Ok(Arc::new(Message::assistant("spawned")))
    }
}

#[tokio::test]
async fn a_call_lifetime_through_an_agents_own_cx_is_an_invalid_spawn() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(SpawnForNoCall));
    let handle = harness.spawn(agent).execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::InvalidSpawn(_))));
    harness.shutdown().await;
}

#[tokio::test]
async fn an_agent_finishes_only_after_its_sub_agents() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new([])),
        Arc::new(SpawnAndFinish(Arc::new(Notify::new()))),
    );
    let handle = harness.spawn(agent).execute().await.unwrap();
    let child = handle.join().await.unwrap().text();
    harness.shutdown().await;

    let records = journal.records();
    let child = finished_at(&records, child.parse().unwrap()).unwrap();
    assert!(child < finished_at(&records, handle.id()).unwrap());
}

/// Keeps its `Cx` after returning.
struct KeepCx(Arc<Mutex<Option<Cx>>>);

#[async_trait]
impl DynTool for KeepCx {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "keep".into(),
            description: "Keep the call's context.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        *self.0.lock().unwrap() = Some(cx);
        Ok(ToolValue::text("kept"))
    }
}

#[tokio::test]
async fn spawning_through_a_finished_calls_context_fails() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let kept = Arc::new(Mutex::new(None));
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "keep", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(KeepCx(kept.clone())));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();

    let cx = kept.lock().unwrap().take().unwrap();
    let spawned = cx.spawn(linger(&Arc::new(Notify::new())), Lifetime::Call).execute().await;
    assert!(matches!(spawned, Err(Error::Cancelled)));
    let detached = cx.spawn(linger(&Arc::new(Notify::new())), Lifetime::Detached).execute().await;
    assert!(detached.is_ok(), "a detached spawn joins no call");
    harness.shutdown().await;
}

/// Spawns a lingering sub-agent from model middleware and leaves it running.
struct SpawnInModelCall(Arc<Mutex<Option<AgentId>>>);

#[async_trait]
impl Middleware<ModelCall> for SpawnInModelCall {
    async fn handle(&self, input: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let handle =
            input.cx.spawn(linger(&Arc::new(Notify::new())), Lifetime::Call).execute().await?;
        *self.0.lock().unwrap() = Some(handle.id());
        next.run(input).await
    }
}

/// Spawns a lingering sub-agent from context middleware and leaves it running.
struct SpawnInContextUpdate(Arc<Mutex<Option<AgentId>>>);

#[async_trait]
impl Middleware<ContextUpdate> for SpawnInContextUpdate {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        let handle =
            input.cx.spawn(linger(&Arc::new(Notify::new())), Lifetime::Call).execute().await?;
        *self.0.lock().unwrap() = Some(handle.id());
        next.run(input).await
    }
}

#[tokio::test]
async fn sub_agents_of_model_and_context_middleware_end_with_their_call() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let (model_child, context_child) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)));
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new([Step::text("done")])), Arc::new(ToolLoop))
            .layer_model(Arc::new(SpawnInModelCall(model_child.clone())))
            .layer_context(Arc::new(SpawnInContextUpdate(context_child.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let records = journal.records();
    let reply = appended_at(&records, handle.id(), Role::Assistant);
    let model_child = finished_at(&records, model_child.lock().unwrap().unwrap()).unwrap();
    let context_child = finished_at(&records, context_child.lock().unwrap().unwrap()).unwrap();
    assert!(model_child < reply, "the model call waits for its sub-agent");
    assert!(context_child < model_child, "the context update ends before the model call starts");
}

/// Spawns a lingering sub-agent that outlives the call, and returns.
struct SpawnForAgent(Arc<Mutex<Option<AgentId>>>);

#[async_trait]
impl DynTool for SpawnForAgent {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "helper".into(),
            description: "Start a helper.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let handle = cx.spawn(linger(&Arc::new(Notify::new())), Lifetime::Agent).execute().await?;
        *self.0.lock().unwrap() = Some(handle.id());
        Ok(ToolValue::text("started"))
    }
}

#[tokio::test]
async fn a_sub_agent_that_outlives_its_call_ends_with_the_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let spawned = Arc::new(Mutex::new(None));
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "helper", json!({}))]),
        Step::text("done"),
    ]));
    let agent =
        Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(SpawnForAgent(spawned.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let records = journal.records();
    let child = finished_at(&records, spawned.lock().unwrap().unwrap()).unwrap();
    assert!(child > appended_at(&records, handle.id(), Role::Tool), "it outlived the call");
    assert!(child < finished_at(&records, handle.id()).unwrap(), "the agent waited for it");
}

#[tokio::test]
async fn shutdown_during_a_call_stops_its_sub_agents_as_shut_down() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let tool = Arc::new(SpawnTool::new(false, true));
    let provider =
        Arc::new(ScriptedProvider::new([Step::tool_uses(vec![("c1", "spawn", json!({}))])]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(tool.clone());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), tool.started.notified()).await.unwrap();
    harness.shutdown().await;
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));

    let child = tool.spawned.lock().unwrap().unwrap();
    let cause = journal.records().iter().find_map(|r| {
        let Event::AgentFinished(finished) = &*r.event else { return None };
        (finished.agent == child).then_some(finished.cancel_cause)
    });
    assert_eq!(cause, Some(Some(CancelCause::ShutDown)));
}

#[tokio::test]
async fn a_spawn_into_a_call_that_ended_before_shutdown_reads_cancelled() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let kept = Arc::new(Mutex::new(None));
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "keep", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(KeepCx(kept.clone())));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;

    let cx = kept.lock().unwrap().take().unwrap();
    let spawned = cx.spawn(linger(&Arc::new(Notify::new())), Lifetime::Call).execute().await;
    assert!(matches!(spawned, Err(Error::Cancelled)), "the call ended, not the runtime");
}

/// Spawns, through its call's context, a sub-agent whose own tool spawns a lingering one, and
/// joins it.
struct SpawnNested(Arc<Mutex<Vec<AgentId>>>);

#[async_trait]
impl DynTool for SpawnNested {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "nested".into(),
            description: "Spawn a sub-agent that spawns another.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let inner = Arc::new(SpawnTool::new(false, false));
        let provider = Arc::new(ScriptedProvider::new([
            Step::tool_uses(vec![("g1", "spawn", json!({}))]),
            Step::text("child done"),
        ]));
        let child = Agent::new(provider, Arc::new(ToolLoop)).tool(inner.clone());
        let handle = cx.spawn(child, Lifetime::Call).execute().await?;
        handle.join().await?;
        let grandchild = inner.spawned.lock().unwrap().unwrap();
        self.0.lock().unwrap().extend([handle.id(), grandchild]);
        Ok(ToolValue::text("nested"))
    }
}

#[tokio::test]
async fn a_call_waits_for_sub_agents_at_every_depth() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let ids = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "nested", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(SpawnNested(ids.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let records = journal.records();
    let ids = ids.lock().unwrap().clone();
    let (child, grandchild) =
        (finished_at(&records, ids[0]).unwrap(), finished_at(&records, ids[1]).unwrap());
    assert!(grandchild < child && child < appended_at(&records, handle.id(), Role::Tool));
}

/// Leaves a task spawning sub-agents through its context as fast as it can, and returns.
struct SpawnInBackground(Arc<Mutex<Vec<AgentId>>>);

#[async_trait]
impl DynTool for SpawnInBackground {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "flood".into(),
            description: "Keep spawning after returning.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let ids = self.0.clone();
        tokio::spawn(async move {
            while let Ok(handle) =
                cx.spawn(linger(&Arc::new(Notify::new())), Lifetime::Call).execute().await
            {
                ids.lock().unwrap().push(handle.id());
            }
        });
        while self.0.lock().unwrap().len() < 3 {
            tokio::task::yield_now().await;
        }
        Ok(ToolValue::text("flooding"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_sub_agent_admitted_before_a_call_closes_finishes_before_its_result() {
    for _ in 0..20 {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let ids = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(ScriptedProvider::new([
            Step::tool_uses(vec![("c1", "flood", json!({}))]),
            Step::text("done"),
        ]));
        let agent =
            Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(SpawnInBackground(ids.clone())));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;

        let records = journal.records();
        let result = appended_at(&records, handle.id(), Role::Tool);
        for id in ids.lock().unwrap().iter() {
            assert!(
                finished_at(&records, *id).is_some_and(|seq| seq < result),
                "{id} outlived the call"
            );
        }
    }
}

#[tokio::test]
async fn a_test_agents_call_sub_agents_end_with_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let agent = Agent::new(common::provider([]), common::waiting());
    let child = cx.spawn(agent, Lifetime::Call).execute().await.unwrap();
    drop(cx);
    let joined = tokio::time::timeout(Duration::from_millis(500), child.join()).await;
    assert!(joined.is_ok(), "the sub-agent outlives the call and the agent it belongs to");
}
