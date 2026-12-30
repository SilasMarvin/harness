//! Custom events recorded with `Cx::record`: journaled in the agent's order, seen by subscribers
//! in that same order, read back by kind, and ignored when resuming.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ToolLoop;
use common::yields;
use futures::FutureExt;
use futures::StreamExt;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Session;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::event::CustomEvent;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Checkpoint {
    label: String,
}

impl CustomEvent for Checkpoint {
    const KIND: &'static str = "record_test.checkpoint";
}

/// An event that wraps another type.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Wrapped(Checkpoint);

impl CustomEvent for Wrapped {
    const KIND: &'static str = "record_test.wrapped";
}

fn checkpoint(label: &str) -> Checkpoint {
    Checkpoint { label: label.into() }
}

/// Records `count` checkpoints labelled `<tag>-<i>`, yielding between them.
struct CheckpointTool;

#[async_trait]
impl DynTool for CheckpointTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "checkpoint".into(),
            description: "Record checkpoints.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let tag = input["tag"].as_str().unwrap_or_default().to_string();
        let count = input["count"].as_u64().unwrap_or(1);
        for i in 0..count {
            let label = format!("{tag}-{i}");
            cx.record(&Checkpoint { label }).await?;
            tokio::task::yield_now().await;
        }
        Ok(ToolValue::text("ok"))
    }
}

fn checkpoint_agent(steps: Vec<Step>) -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new(steps)), Arc::new(ToolLoop))
        .tool(Arc::new(CheckpointTool))
}

/// An event's kind, with the label for a checkpoint and the role for an appended message.
fn describe(ev: &Event) -> String {
    match ev {
        Event::Custom(custom) => match custom.parse::<Checkpoint>() {
            Some(Ok(c)) => format!("checkpoint:{}", c.label),
            _ => ev.tag().to_string(),
        },
        Event::MessageAppended(m) => format!("message:{:?}", m.message.role).to_lowercase(),
        _ => ev.tag().to_string(),
    }
}

/// `agent`'s durable events among `events`, described.
fn durable_of(events: &[Arc<Event>], agent: AgentId) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.is_durable() && e.agent() == Some(agent))
        .map(|e| describe(e))
        .collect()
}

fn journaled(journal: &MemoryJournal, agent: AgentId) -> Vec<String> {
    journal.events_of(agent).iter().map(|e| describe(e)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn recorded_events_are_journaled_in_the_agents_order() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let steps = vec![
        Step::tool_use("c1", "checkpoint", json!({"tag": "a", "count": 2})),
        Step::text("done"),
    ];
    let handle = harness.spawn(checkpoint_agent(steps)).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();

    assert_eq!(
        journaled(&journal, id),
        vec![
            "agent_spawned",
            "message:user",
            "message:assistant",
            "model_call_completed",
            "checkpoint:a-0",
            "checkpoint:a-1",
            "message:tool",
            "message:assistant",
            "model_call_completed",
            "agent_finished",
        ]
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_records_reach_the_journal_and_subscribers_in_one_order() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let calls = (0..8).map(|i| {
        (format!("c{i}"), "checkpoint".to_string(), json!({"tag": format!("t{i}"), "count": 20}))
    });
    let steps = vec![Step::tool_uses(calls), Step::text("done")];
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let handle = harness.spawn(checkpoint_agent(steps)).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();
    let subscribed = harness_testing::drain_events(rx, 1, std::time::Duration::from_secs(5)).await;
    harness.shutdown().await;

    let journaled = journaled(&journal, id);
    assert_eq!(journaled.iter().filter(|d| d.starts_with("checkpoint:")).count(), 160);
    assert_eq!(durable_of(&subscribed, id), journaled);
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Phase {
    step: u32,
}

impl CustomEvent for Phase {
    const KIND: &'static str = "record_test.phase";
}

#[tokio::test(flavor = "multi_thread")]
async fn records_are_durable_and_read_back_by_kind() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let cx = Cx::for_test(&harness);

    cx.record(&Phase { step: 2 }).await.unwrap();
    cx.record(&checkpoint("note")).await.unwrap();
    cx.emit(&Phase { step: 3 }).unwrap();

    let records = journal.records();
    assert_eq!(records.len(), 2, "emitted events are not journaled");
    assert!(records[0].event.is_durable());
    assert_eq!(records[0].event.agent(), Some(cx.agent_id()));
    assert_eq!(records[0].custom::<Phase>().unwrap().unwrap(), Phase { step: 2 });
    assert!(records[0].custom::<Checkpoint>().is_none(), "another kind");
    assert_eq!(records[1].custom::<Checkpoint>().unwrap().unwrap(), checkpoint("note"));
    let line = serde_json::to_value(&records[0]).unwrap();
    assert_eq!(line["event"]["event"], "custom");
    assert_eq!(line["event"]["kind"], "record_test.phase");
    let back: Record = serde_json::from_value(line).unwrap();
    assert_eq!(back.custom::<Phase>().unwrap().unwrap(), Phase { step: 2 });
    harness.shutdown().await;
}

/// Hands out its `Cx`, then finishes.
struct LeakCx(Arc<Mutex<Option<Cx>>>);

#[async_trait]
impl Policy for LeakCx {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "LeakCx".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        *self.0.lock().unwrap() = Some(session.cx().clone());
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn record_fails_once_the_agent_has_finished() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let slot = Arc::new(Mutex::new(None));
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(LeakCx(slot.clone())));
    harness.spawn(agent).prompt("").execute().await.unwrap().join().await.unwrap();

    let cx = slot.lock().unwrap().take().unwrap();
    let result = cx.record(&checkpoint("late")).await;
    assert!(matches!(result, Err(Error::Closed)), "got: {result:?}");
    assert_eq!(journaled(&journal, cx.agent_id()).last().unwrap(), "agent_finished");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_ignores_custom_and_unknown_durable_events() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let steps = vec![Step::tool_use("c1", "checkpoint", json!({"tag": "a"})), Step::text("one")];
    let handle = harness.spawn(checkpoint_agent(steps)).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();
    let unknown: Record = serde_json::from_value(json!({
        "seq": 0, "ts_millis": 0,
        "event": {"event": "record_test_gone", "agent": id, "x": 1},
    }))
    .unwrap();
    journal.append(&[unknown.event]).await.unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("two")]));
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop));
    harness.resume(id, agent).execute().await.unwrap().join().await.unwrap();
    let roles: Vec<_> = provider.requests()[0].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles.len(), 4, "user, tool use, tool result, reply: {roles:?}");
    harness.shutdown().await;
}

/// Records `label` unless it recorded one before a resume, and returns every label it has
/// recorded, read back from its journal.
struct RecallsLabels(&'static str);

#[async_trait]
impl Policy for RecallsLabels {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RecallsLabels".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let recall = |records: Vec<Result<Record>>| -> Result<Vec<String>> {
            let mut labels = Vec::new();
            for record in records {
                if let Some(parsed) = record?.custom::<Checkpoint>() {
                    labels.push(parsed?.label);
                }
            }
            Ok(labels)
        };
        if recall(session.records().collect().await)?.is_empty() {
            session.cx().record(&checkpoint(self.0)).await?;
        }
        let labels = recall(session.records().collect().await)?;
        Ok(Arc::new(Message::assistant(labels.join(","))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_policy_reads_back_the_records_of_its_earlier_runs() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = |label| {
        Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(RecallsLabels(label)))
    };
    let original = agent("first").instructions("original");
    let first = harness.spawn(original).execute().await.unwrap();
    assert_eq!(first.join().await.unwrap().text(), "first");
    // Changed instructions journal a checkpoint, which precedes this run's reads.
    let changed = agent("second").instructions("changed");
    let resumed = harness.resume(first.id(), changed).execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "first");
    let checkpointed = journal.events_of(first.id());
    assert!(checkpointed.iter().any(|e| matches!(e.as_ref(), Event::ContextCheckpoint(_))));

    harness.shutdown().await;

    let unjournaled = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = unjournaled.spawn(agent("lost")).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "", "nothing is read back without a journal");
    unjournaled.shutdown().await;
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
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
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
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "checkpoint".into(),
            description: "Record a checkpoint.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        self.0.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        cx.record(&checkpoint("a")).await?;
        Ok(ToolValue::text("ok"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_mid_record_still_delivers_the_journaled_event_to_subscribers() {
    let journal = Arc::new(StoresThenStalls {
        inner: Arc::new(MemoryJournal::new()),
        armed: false.into(),
        stored: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let harness = Harness::builder(journal.clone()).build();
    let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let steps = vec![Step::tool_use("c1", "checkpoint", json!({})), Step::text("done")];
    let agent = Agent::new(Arc::new(ScriptedProvider::new(steps)), Arc::new(ToolLoop))
        .tool(Arc::new(ArmThenRecord(journal.clone())));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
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
    let seen: Vec<_> = events.collect().await;
    assert_eq!(durable_of(&seen, id), journaled, "subscribers see every journaled event");
}

#[tokio::test(flavor = "multi_thread")]
async fn recording_after_shutdown_fails_rather_than_journaling_nowhere() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let cx = Cx::for_test(&harness);
    harness.shutdown().await;
    let result = cx.record(&checkpoint("late")).await;
    assert!(matches!(&result, Err(Error::Closed)), "{result:?}");
}

/// What it asked for before is written, and the shutdown waits for that.
#[tokio::test]
async fn a_test_agent_records_nothing_more_once_a_shutdown_has_begun() {
    let journal = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let hold = gate.clone();
    let faulty = FaultyJournal::new(&journal, move |_, _| Some(Fault::Hold(hold.clone())));
    let harness = Harness::builder(faulty).build();
    let cx = Cx::for_test(&harness);
    let (first, second) = (checkpoint("first"), checkpoint("second"));
    let mut before = Box::pin(cx.record(&first));
    assert!(futures::poll!(before.as_mut()).is_pending());
    let mut shutdown = Box::pin(harness.shutdown());
    assert!(futures::poll!(shutdown.as_mut()).is_pending());
    gate.open();
    gate.open();
    let after = cx.record(&second).await;
    assert!(matches!(&after, Err(Error::Closed)), "{after:?}");
    before.await.unwrap();
    shutdown.await;
    assert_eq!(journaled(&journal, cx.agent_id()).len(), 1);
}

#[tokio::test]
async fn a_record_asked_for_by_a_test_agent_is_written_though_its_cx_is_dropped() {
    let journal = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let hold = gate.clone();
    let faulty = FaultyJournal::new(&journal, move |append, _| {
        (append == 1).then(|| Fault::Hold(hold.clone()))
    });
    let harness = Harness::builder(faulty).build();
    let cx = Cx::for_test(&harness);
    let id = cx.agent_id();
    let [mut first, mut second] =
        [cx.clone(), cx].map(|cx| async move { cx.record(&Phase { step: 1 }).await }.boxed());
    assert!(futures::poll!(first.as_mut()).is_pending());
    assert!(futures::poll!(second.as_mut()).is_pending());
    gate.reached().await;
    drop((first, second));
    yields().await;
    gate.open();
    while !harness.live_agents().is_empty() {
        yields().await;
    }
    assert_eq!(journaled(&journal, id).len(), 2, "it is there until its records are written");
    harness.shutdown().await;
}

#[tokio::test]
async fn an_event_that_wraps_another_type_parses_back() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    Cx::for_test(&harness).record(&Wrapped(checkpoint("inner"))).await.unwrap();
    let read = journal.records()[0].custom::<Wrapped>().unwrap().unwrap();
    assert_eq!(read, Wrapped(checkpoint("inner")));
}

#[tokio::test]
async fn a_record_holds_when_it_was_appended() {
    let since_epoch = || std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let before = since_epoch();
    let agent = common::looping([Step::text("done")]);
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    let after = since_epoch();
    let records = journal.records();
    assert!(records.iter().all(|record| (before..=after).contains(&record.ts_millis)));
}
