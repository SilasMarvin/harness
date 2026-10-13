//! Custom durable events recorded with `Cx::record`: journaled in the agent's order, seen by
//! observers in that same order, refused when they are not the agent's own custom durable events,
//! and ignored when resuming.

mod common;

use std::any::Any;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::ToolLoop;
use common::event_kind;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::MessageAppended;
use harness_core::ModelCallStarted;
use harness_core::Observer;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Session;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

#[derive(Debug, Serialize, Deserialize)]
struct Checkpoint {
    agent: AgentId,
    label: String,
}

#[typetag::serde(name = "record_test_checkpoint")]
impl Event for Checkpoint {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn durable(&self) -> bool {
        true
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Records `count` checkpoints labelled `<tag>-<i>`, yielding between them.
struct CheckpointTool;

#[async_trait]
impl DynTool for CheckpointTool {
    fn name(&self) -> &str {
        "checkpoint"
    }
    fn description(&self) -> &str {
        "Record checkpoints."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let tag = input["tag"].as_str().unwrap_or_default().to_string();
        let count = input["count"].as_u64().unwrap_or(1);
        for i in 0..count {
            let label = format!("{tag}-{i}");
            cx.record(Checkpoint { agent: cx.agent_id(), label }).await?;
            tokio::task::yield_now().await;
        }
        Ok(ToolValue::text("ok"))
    }
}

fn checkpoint_agent(steps: Vec<Step>) -> Agent {
    Agent::new(ScriptedProvider::new(steps), Arc::new(ToolLoop)).tool(Arc::new(CheckpointTool))
}

/// An event's kind, with the label for a checkpoint and the role for an appended message.
fn describe(ev: &dyn Event) -> String {
    if let Some(c) = ev.as_any().downcast_ref::<Checkpoint>() {
        return format!("checkpoint:{}", c.label);
    }
    if let Some(m) = ev.as_any().downcast_ref::<MessageAppended>() {
        return format!("message:{:?}", m.message.role).to_lowercase();
    }
    event_kind(ev).to_string()
}

/// Every durable event observed, described.
#[derive(Default)]
struct Durable(Mutex<Vec<(Option<AgentId>, String)>>);

#[async_trait]
impl Observer for Durable {
    async fn observe(&self, ev: &dyn Event) {
        if ev.durable() {
            self.0.lock().unwrap().push((ev.agent(), describe(ev)));
        }
    }
}

impl Durable {
    fn of(&self, agent: AgentId) -> Vec<String> {
        let events = self.0.lock().unwrap();
        events.iter().filter(|(a, _)| *a == Some(agent)).map(|(_, d)| d.clone()).collect()
    }
}

fn journaled(journal: &MemoryJournal, agent: AgentId) -> Vec<String> {
    journal.events_of(agent).iter().map(|e| describe(&**e)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn recorded_events_are_journaled_in_the_agents_order() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let steps = vec![
        Step::tool_call("c1", "checkpoint", json!({"tag": "a", "count": 2})),
        Step::text("done"),
    ];
    let mut handle = harness.spawn(checkpoint_agent(steps)).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();

    assert_eq!(
        journaled(&journal, id),
        vec![
            "agent_spawned",
            "message:user",
            "message:assistant",
            "checkpoint:a-0",
            "checkpoint:a-1",
            "message:tool",
            "message:assistant",
            "agent_finished",
        ]
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_records_reach_the_journal_and_observers_in_one_order() {
    let journal = MemoryJournal::new();
    let observer = Arc::new(Durable::default());
    let harness = Harness::builder().journal(journal.clone()).observer(observer.clone()).build();
    let calls = (0..8).map(|i| {
        (format!("c{i}"), "checkpoint".to_string(), json!({"tag": format!("t{i}"), "count": 20}))
    });
    let steps = vec![Step::tool_calls(calls), Step::text("done")];
    let rx = harness.subscribe();
    let mut handle = harness.spawn(checkpoint_agent(steps)).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();
    let subscribed = harness_testing::drain_bus(rx, 1, std::time::Duration::from_secs(5)).await;
    harness.shutdown().await;

    let journaled = journaled(&journal, id);
    assert_eq!(journaled.iter().filter(|d| d.starts_with("checkpoint:")).count(), 160);
    assert_eq!(observer.of(id), journaled);
    let subscribed: Vec<String> = subscribed
        .iter()
        .filter(|e| e.durable() && e.agent() == Some(id))
        .map(|e| describe(&**e))
        .collect();
    assert_eq!(subscribed, journaled);
}

#[tokio::test(flavor = "multi_thread")]
async fn record_refuses_events_that_are_not_the_agents_own_custom_durable_events() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let cx = Cx::for_test(&harness);
    let agent = cx.agent_id();

    let refused = [
        cx.record(ModelCallStarted { agent, call: 1, turn: Some(1) }).await,
        cx.record(Checkpoint { agent: AgentId::new(), label: "foreign".into() }).await,
        cx.record(MessageAppended {
            agent,
            message: Arc::new(Message::user("x")),
            usage: None,
            stop: None,
        })
        .await,
        cx.record(AgentSpawned {
            agent,
            lineage: Lineage::root(),
            policy: "p".into(),
            name: None,
            resumed: false,
            tool_use: None,
        })
        .await,
        cx.record(AgentFinished { agent, message: None, error: None, cancel_cause: None }).await,
    ];
    for result in refused {
        assert!(matches!(result, Err(Error::InvalidEvent(_))), "got: {result:?}");
    }
    assert!(journal.records().is_empty());

    cx.record(Checkpoint { agent, label: "ok".into() }).await.unwrap();
    assert_eq!(journaled(&journal, agent), vec!["checkpoint:ok"]);
    harness.shutdown().await;
}

/// Hands out its `Cx`, then finishes.
struct LeakCx(Arc<Mutex<Option<Cx>>>);

#[async_trait]
impl Policy for LeakCx {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        *self.0.lock().unwrap() = Some(session.cx().clone());
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn record_fails_once_the_agent_has_finished() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let slot = Arc::new(Mutex::new(None));
    let agent = Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(LeakCx(slot.clone())));
    harness.spawn(agent).prompt("").execute().await.unwrap().join().await.unwrap();

    let cx = slot.lock().unwrap().take().unwrap();
    let result = cx.record(Checkpoint { agent: cx.agent_id(), label: "late".into() }).await;
    assert!(matches!(result, Err(Error::Closed)), "got: {result:?}");
    assert_eq!(journaled(&journal, cx.agent_id()).last().unwrap(), "agent_finished");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_ignores_custom_and_unknown_durable_events() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let steps = vec![Step::tool_call("c1", "checkpoint", json!({"tag": "a"})), Step::text("one")];
    let mut handle = harness.spawn(checkpoint_agent(steps)).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();
    let unknown: Record = serde_json::from_value(json!({
        "seq": 0, "ts_millis": 0,
        "event": {"event": "record_test_gone", "agent": id, "x": 1},
    }))
    .unwrap();
    journal.append(&[unknown.event]).await.unwrap();

    let provider = ScriptedProvider::new(vec![Step::text("two")]);
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop));
    harness.spawn(agent).resume_from(id).execute().await.unwrap().join().await.unwrap();
    let roles: Vec<_> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles.len(), 4, "user, tool use, tool result, reply: {roles:?}");
    harness.shutdown().await;
}

/// A [`MemoryJournal`] that, once armed, stores the next append and then waits for `release`
/// before returning, as a journal does when a cancel lands while it waits for its write to be
/// flushed.
struct StoresThenStalls {
    inner: Arc<MemoryJournal>,
    armed: std::sync::atomic::AtomicBool,
    stored: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl Journal for StoresThenStalls {
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<()> {
        self.inner.append(events).await?;
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.stored.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }

    fn load(&self, agent: AgentId) -> futures::stream::BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }

    fn agents(&self) -> futures::stream::BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

/// Arms its journal, then records one checkpoint.
struct ArmThenRecord(Arc<StoresThenStalls>);

#[async_trait]
impl DynTool for ArmThenRecord {
    fn name(&self) -> &str {
        "checkpoint"
    }
    fn description(&self) -> &str {
        "Record a checkpoint."
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn call(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        self.0.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        cx.record(Checkpoint { agent: cx.agent_id(), label: "a".into() }).await?;
        Ok(ToolValue::text("ok"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_mid_record_still_delivers_the_journaled_event_to_observers() {
    let journal = Arc::new(StoresThenStalls {
        inner: MemoryJournal::new(),
        armed: false.into(),
        stored: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let observer = Arc::new(Durable::default());
    let harness = Harness::builder().journal(journal.clone()).observer(observer.clone()).build();
    let steps = vec![Step::tool_call("c1", "checkpoint", json!({})), Step::text("done")];
    let agent = Agent::new(ScriptedProvider::new(steps), Arc::new(ToolLoop))
        .tool(Arc::new(ArmThenRecord(journal.clone())));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    journal.stored.notified().await;
    handle.cancel();
    // Let the cancel abort the tool before the write returns, so the write is still in flight.
    tokio::time::sleep(Duration::from_millis(50)).await;
    journal.release.notify_one();
    let result = handle.join().await;
    assert!(matches!(result, Err(Error::Cancelled)), "got: {:?}", result.map(|m| m.text()));
    harness.shutdown().await;

    let journaled = journaled(&journal.inner, id);
    assert!(journaled.contains(&"checkpoint:a".to_string()), "{journaled:?}");
    assert_eq!(observer.of(id), journaled, "observers see every journaled event");
}

#[tokio::test(flavor = "multi_thread")]
async fn recording_after_shutdown_fails_rather_than_journaling_nowhere() {
    let harness = Harness::builder().journal(MemoryJournal::new()).build();
    let cx = Cx::for_test(&harness);
    harness.shutdown().await;
    let result = cx.record(Checkpoint { agent: cx.agent_id(), label: "late".into() }).await;
    assert!(matches!(&result, Err(Error::Journal(m)) if m.contains("shut down")), "{result:?}");
}
