mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Event;
use harness_core::NoopJournal;
use harness_core::event::*;
use harness_core::middleware::*;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use harness_testing::transcript;

/// The stop reason of the reply the history ends with, if it ends with one.
fn final_stop(session: &Session) -> Option<StopReason> {
    let last = session.history().last()?;
    let reply = session.last_reply().filter(|r| Arc::ptr_eq(&r.outcome.message, last))?;
    Some(reply.outcome.stop.clone())
}

fn seed() -> Vec<Arc<Message>> {
    vec![
        Message::user("old question"),
        Message::assistant("old answer"),
        Message::user("recent question"),
        Message::assistant("recent answer"),
    ]
    .into_iter()
    .map(Arc::new)
    .collect()
}
fn replacement(session: &Session) -> Vec<Arc<Message>> {
    let start = session.history().iter().rposition(|m| m.role == Role::User).unwrap();
    let mut out = vec![session.history()[0].clone(), Arc::new(Message::user("summary"))];
    out.extend_from_slice(&session.history()[start..]);
    out
}

struct Prepare {
    finish: bool,
    suffix: bool,
}
#[async_trait]
impl Policy for Prepare {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Prepare".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.call(request).await?;
        assert_eq!(session.cx().turn(), 3);
        let compacted = replacement(session);
        session.checkpoint_context(compacted).await?;
        assert_eq!(session.cx().turn(), 3);
        assert_eq!(final_stop(session), Some(StopReason::EndTurn));
        if self.suffix {
            session.push(Message::user("suffix")).await?;
        }
        if self.finish {
            let request = session.build_request().await?;
            return Ok(session.call(request).await?.message);
        }
        Ok(session.last_reply().unwrap().outcome.message.clone())
    }
}
struct Continue;
#[async_trait]
impl Policy for Continue {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Continue".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        assert_eq!(session.cx().turn(), 3);
        assert_eq!(final_stop(session), None, "the suffix resets the checkpoint's stop state");
        assert_eq!(session.history().last().unwrap().text(), "suffix");
        let request = session.build_request().await?;
        Ok(session.call(request).await?.message)
    }
}

#[tokio::test]
async fn resumed_and_uninterrupted_context_counters_and_suffix_are_equivalent() {
    let full = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![Step::text("reply"), Step::text("next")])),
        Arc::new(Prepare { finish: true, suffix: true }),
    )
    .instructions("trusted");
    let uninterrupted = full.spawn(agent).seed(seed()).execute().await.unwrap();
    uninterrupted.join().await.unwrap();
    let expected = serde_json::to_value(&uninterrupted.snapshot().history).unwrap();
    assert_eq!(uninterrupted.snapshot().turn, 4);
    full.shutdown().await;

    let journal = Arc::new(MemoryJournal::new());
    let first = Harness::builder(journal.clone()).build();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![Step::text("reply")])),
        Arc::new(Prepare { finish: false, suffix: true }),
    )
    .instructions("trusted");
    let handle = first.spawn(agent).seed(seed()).execute().await.unwrap();
    handle.join().await.unwrap();
    let id = handle.id();
    first.shutdown().await;
    let raw = transcript(journal.records());
    assert!(raw.iter().any(|m| m.text() == "old question"));
    assert!(!raw.iter().any(|m| m.text() == "summary"), "raw projection ignores checkpoint events");
    let rebuilt = serde_json::to_value(history(journal.records()).unwrap()).unwrap();
    let resumed = Harness::builder(journal).build();
    let mut events = resumed.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new(vec![Step::text("next")])), Arc::new(Continue))
            .instructions("trusted");
    let handle = resumed.resume(id, agent).execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(serde_json::to_value(&handle.snapshot().history).unwrap(), expected);
    let before_next = &handle.snapshot().history[..handle.snapshot().history.len() - 1];
    assert_eq!(rebuilt, serde_json::to_value(before_next).unwrap(), "what the resume started from");
    assert_eq!(handle.snapshot().turn, 4);
    resumed.shutdown().await;
    let mut model_turns = vec![];
    while let Ok(event) = events.recv().await {
        if let Event::ModelCallStarted(call) = event.as_ref() {
            model_turns.push(call.turn);
        }
    }
    assert_eq!(model_turns, [Some(4)]);
}

struct Inspect {
    compacted: bool,
    turn: u32,
    stop: Option<StopReason>,
    tools: bool,
}
#[async_trait]
impl Policy for Inspect {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Inspect".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        assert_eq!(session.cx().turn(), self.turn);
        assert_eq!(final_stop(session), self.stop.clone());
        assert_eq!(session.history()[0].text(), "trusted");
        assert_eq!(session.history().iter().any(|m| m.text() == "summary"), self.compacted);
        if self.tools {
            check_tool_pairing(session.history()).unwrap();
            assert_eq!(session.history().last().unwrap().role, Role::Tool);
            let block = session.history().last().unwrap().content[0].as_tool_result().unwrap();
            assert_eq!(render_text(&block.content), "cancelled");
        }
        Ok(Arc::new(Message::assistant("inspected")))
    }
}
#[tokio::test]
async fn checkpoint_stop_state_is_restored_without_suffix() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let h = harness
        .spawn(
            Agent::new(
                Arc::new(ScriptedProvider::new(vec![Step::text("reply")])),
                Arc::new(Prepare { finish: false, suffix: false }),
            )
            .instructions("trusted"),
        )
        .seed(seed())
        .execute()
        .await
        .unwrap();
    h.join().await.unwrap();
    let id = h.id();
    harness.shutdown().await;
    let harness = Harness::builder(journal).build();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let h = harness
        .resume(
            id,
            Agent::new(
                provider.clone(),
                Arc::new(Inspect {
                    compacted: true,
                    turn: 3,
                    stop: Some(StopReason::EndTurn),
                    tools: false,
                }),
            ),
        )
        .execute()
        .await
        .unwrap();
    h.join().await.unwrap();
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

struct InvalidReplacements;
#[async_trait]
impl Policy for InvalidReplacements {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "InvalidReplacements".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let original = serde_json::to_value(session.history()).unwrap();
        assert!(session.checkpoint_context(vec![]).await.is_err());
        let mut bad = replacement(session);
        bad.insert(
            1,
            Arc::new(Message::tool_results(vec![ToolResult {
                id: "orphan".into(),
                content: text_content("x"),
                is_error: false,
                error_kind: None,
            }])),
        );
        assert!(session.checkpoint_context(bad).await.is_err());
        assert_eq!(serde_json::to_value(session.history()).unwrap(), original);
        let mut bad = replacement(session);
        for _ in 0..3 {
            bad.insert(1, Arc::new(Message::assistant("invented turn")));
        }
        assert!(session.checkpoint_context(bad).await.is_err());
        let good = replacement(session);
        session.checkpoint_context(good).await?;
        Ok(Arc::new(Message::assistant("validated")))
    }
}
#[tokio::test]
async fn invalid_context_and_forged_checkpoint_are_rejected_without_poisoning() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let h = harness
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(InvalidReplacements))
                .instructions("trusted"),
        )
        .seed(seed())
        .execute()
        .await
        .unwrap();
    h.join().await.unwrap();
    assert_eq!(
        journal
            .records()
            .iter()
            .filter(|r| matches!(*r.event, Event::ContextCheckpoint(_)))
            .count(),
        1
    );
    harness.shutdown().await;
}

struct LeaveTool;
#[async_trait]
impl Policy for LeaveTool {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "LeaveTool".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let good = replacement(session);
        session.checkpoint_context(good).await?;
        let request = session.build_request().await?;
        session.call(request).await?;
        let unchanged = session.history().to_vec();
        assert!(matches!(
            session.checkpoint_context(unchanged).await,
            Err(Error::UnansweredToolUses(_))
        ));
        Err(Error::Failed("stopped before dispatch".into()))
    }
}
#[tokio::test]
async fn unfinished_tools_are_rejected_at_checkpoint_and_answered_when_the_agent_finishes() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let h = harness
        .spawn(
            Agent::new(
                Arc::new(ScriptedProvider::new(vec![Step::tool_use(
                    "pending",
                    "tool",
                    serde_json::json!({}),
                )])),
                Arc::new(LeaveTool),
            )
            .instructions("trusted"),
        )
        .seed(seed())
        .execute()
        .await
        .unwrap();
    assert!(h.join().await.is_err());
    let id = h.id();
    harness.shutdown().await;
    let harness = Harness::builder(journal).build();
    let h = harness
        .resume(
            id,
            Agent::new(
                Arc::new(ScriptedProvider::new(vec![])),
                Arc::new(Inspect { compacted: true, turn: 3, stop: None, tools: true }),
            ),
        )
        .execute()
        .await
        .unwrap();
    h.join().await.unwrap();
    harness.shutdown().await;
}

#[derive(Clone, Copy)]
enum Failure {
    Before,
    After,
    Pause,
}
struct FaultJournal {
    inner: Arc<MemoryJournal>,
    mode: Failure,
    committed: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait]
impl Journal for FaultJournal {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        let checkpoint = events.iter().any(|e| matches!(e.as_ref(), Event::ContextCheckpoint(_)));
        if checkpoint && matches!(self.mode, Failure::Before) {
            return Err(Error::Journal("before commit".into()));
        }
        self.inner.append(events).await?;
        if checkpoint {
            match self.mode {
                Failure::After => {
                    return Err(Error::Journal("reported failure after commit".into()));
                }
                Failure::Pause => {
                    self.committed.notify_one();
                    self.release.notified().await;
                }
                Failure::Before => unreachable!(),
            }
        }
        Ok(())
    }
    fn load(&self, id: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(id)
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}
struct FaultPolicy(Arc<FaultJournal>, bool);
struct ReplaceContext;
#[async_trait]
impl Middleware<ContextUpdate> for ReplaceContext {
    async fn handle(
        &self,
        mut input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        let start = input.history.iter().rposition(|m| m.role == Role::User).unwrap();
        let mut out = vec![input.history[0].clone(), Arc::new(Message::user("summary"))];
        out.extend_from_slice(&input.history[start..]);
        input.history = out;
        next.run(input).await
    }
}
#[async_trait]
impl Policy for FaultPolicy {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "FaultPolicy".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let before = serde_json::to_value(session.history()).unwrap();
        let proposed = replacement(session);
        if matches!(self.0.mode, Failure::Pause) {
            let mut pending = Box::pin(async {
                if self.1 {
                    session.build_request().await.map(|_| ())
                } else {
                    session.checkpoint_context(proposed).await
                }
            });
            tokio::select! {
                result=&mut pending=>panic!("checkpoint must pause: {result:?}"),
                _=self.0.committed.notified()=>{}
            }
            drop(pending);
            assert_eq!(serde_json::to_value(session.history()).unwrap(), before);
            self.0.release.notify_one();
            session.push(Message::user("after")).await?;
            let history: Vec<_> = session.history().iter().map(|m| m.text()).collect();
            let kept = ["trusted", "summary", "recent question", "recent answer", "after"];
            assert_eq!(history, kept);
            return Ok(Arc::new(Message::assistant("done")));
        }
        let result = if self.1 {
            session.build_request().await.map(|_| ())
        } else {
            session.checkpoint_context(proposed).await
        };
        assert!(matches!(result, Err(Error::Journal(_))));
        assert_eq!(serde_json::to_value(session.history()).unwrap(), before);
        assert_eq!(session.cx().turn(), 2);
        assert!(matches!(
            session.push(Message::user("must not append")).await,
            Err(Error::Journal(_))
        ));
        let request = ModelRequest {
            messages: session.history().to_vec(),
            tools: Vec::new(),
            params: ModelParams::default(),
        };
        assert!(matches!(session.sample(request).await, Err(Error::Journal(_))));
        assert!(matches!(
            session.dispatch(NonZeroUsize::new(16).unwrap()).await,
            Err(Error::Journal(_))
        ));
        assert!(matches!(session.build_request().await, Err(Error::Journal(_))));
        let proposed = replacement(session);
        assert!(matches!(session.checkpoint_context(proposed).await, Err(Error::Journal(_))));
        Err(Error::Cancelled)
    }
}
#[tokio::test]
async fn a_failed_checkpoint_poisons_the_session_and_a_dropped_one_takes_effect() {
    for (mode, layered) in [Failure::Before, Failure::After, Failure::Pause]
        .into_iter()
        .flat_map(|mode| [(mode, false), (mode, true)])
    {
        let inner = Arc::new(MemoryJournal::new());
        let journal = Arc::new(FaultJournal {
            inner: inner.clone(),
            mode,
            committed: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let harness = Harness::builder(journal.clone()).build();
        let h = harness
            .spawn(
                Agent::new(
                    Arc::new(ScriptedProvider::new(vec![])),
                    Arc::new(FaultPolicy(journal, layered)),
                )
                .layer_context(Arc::new(ReplaceContext))
                .instructions("trusted"),
            )
            .seed(seed())
            .execute()
            .await
            .unwrap();
        let result = h.join().await;
        match mode {
            Failure::Pause => assert_eq!(result.unwrap().text(), "done"),
            Failure::Before | Failure::After => {
                assert!(matches!(result, Err(Error::Journal(_))), "{result:?}");
            }
        }
        let id = h.id();
        harness.shutdown().await;
        let harness = Harness::builder(inner).build();
        let h = harness
            .resume(
                id,
                Agent::new(
                    Arc::new(ScriptedProvider::new(vec![])),
                    Arc::new(Inspect {
                        compacted: !matches!(mode, Failure::Before),
                        turn: 2,
                        stop: None,
                        tools: false,
                    }),
                ),
            )
            .execute()
            .await
            .unwrap();
        h.join().await.unwrap();
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn newest_unsupported_or_malformed_checkpoint_fails_instead_of_falling_back() {
    for kind in ["version", "turn", "pairing"] {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let h = harness
            .spawn(
                Agent::new(
                    Arc::new(ScriptedProvider::new(vec![Step::text("reply")])),
                    Arc::new(Prepare { finish: false, suffix: false }),
                )
                .instructions("trusted"),
            )
            .seed(seed())
            .execute()
            .await
            .unwrap();
        h.join().await.unwrap();
        let id = h.id();
        let mut messages = h.snapshot().history.clone();
        harness.shutdown().await;
        if kind == "pairing" {
            messages.push(Arc::new(Message::tool_results(vec![ToolResult {
                id: "orphan".into(),
                content: text_content("x"),
                is_error: false,
                error_kind: None,
            }])));
        }
        journal
            .append(&[Arc::new(Event::from(ContextCheckpoint {
                agent: id,
                version: if kind == "version" { 999 } else { ContextCheckpoint::VERSION },
                lineage: Lineage::root(),
                messages,
                turn: if kind == "turn" { 0 } else { 3 },
                last_stop: Some(StopReason::EndTurn),
                last_usage: None,
                interrupted: false,
            }))])
            .await
            .unwrap();
        let harness = Harness::builder(journal).build();
        let result = harness
            .resume(id, Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(Continue)))
            .execute()
            .await;
        assert!(matches!(result, Err(Error::Journal(_))), "{kind}");
        harness.shutdown().await;
    }
}

struct ChildCheckpoint(std::sync::Mutex<Option<AgentId>>);
#[async_trait]
impl Policy for ChildCheckpoint {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ChildCheckpoint".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let child = session
            .cx()
            .spawn(
                Agent::new(
                    Arc::new(ScriptedProvider::new(vec![Step::text("reply")])),
                    Arc::new(Prepare { finish: false, suffix: false }),
                )
                .instructions("trusted"),
                Lifetime::Agent,
            )
            .seed(seed())
            .execute()
            .await?;
        let result = child.join().await?;
        *self.0.lock().unwrap() = Some(child.id());
        Ok(result)
    }
}
struct InspectLineage(Lineage);
#[async_trait]
impl Policy for InspectLineage {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "InspectLineage".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        assert_eq!(session.cx().lineage(), &self.0);
        assert_eq!(session.cx().turn(), 3);
        let context = session.history().to_vec();
        session.checkpoint_context(context).await?;
        Ok(session.last_reply().unwrap().outcome.message.clone())
    }
}
#[tokio::test]
async fn nonroot_lineage_survives_repeated_checkpoint_and_resume() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let parent_policy = Arc::new(ChildCheckpoint(std::sync::Mutex::new(None)));
    let parent = harness
        .spawn(Agent::new(Arc::new(ScriptedProvider::new(vec![])), parent_policy.clone()))
        .prompt("spawn child")
        .execute()
        .await
        .unwrap();
    parent.join().await.unwrap();
    let id = parent_policy.0.lock().unwrap().unwrap();
    let lineage = Lineage::root().child(parent.id());
    harness.shutdown().await;
    for _ in 0..2 {
        let harness = Harness::builder(journal.clone()).build();
        let handle = harness
            .resume(
                id,
                Agent::new(
                    Arc::new(ScriptedProvider::new(vec![])),
                    Arc::new(InspectLineage(lineage.clone())),
                ),
            )
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        harness.shutdown().await;
    }
}

#[test]
fn checkpoint_serialization_requires_all_runtime_metadata() {
    let checkpoint: Arc<Event> = Arc::new(Event::from(ContextCheckpoint {
        agent: AgentId::new(),
        version: ContextCheckpoint::VERSION,
        lineage: Lineage::root(),
        messages: vec![Arc::new(Message::user("current"))],
        turn: 0,
        last_stop: None,
        last_usage: None,
        interrupted: false,
    }));
    let value = serde_json::to_value(Record { seq: 1, ts_millis: 1, event: checkpoint }).unwrap();
    assert!(serde_json::from_value::<Record>(value.clone()).is_ok());
    for field in ["version", "lineage", "messages", "turn", "last_stop"] {
        let mut malformed = value.clone();
        malformed["event"].as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<Record>(malformed).is_err(), "{field}");
    }
}

struct CancelDuringPreparation(Arc<FaultJournal>);
#[async_trait]
impl Policy for CancelDuringPreparation {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "CancelDuringPreparation".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let cx = session.cx().clone();
        let mut pending = Box::pin(session.build_request());
        tokio::select! {
            result = &mut pending => panic!("must wait for durable write: {}", result.is_ok()),
            _ = self.0.committed.notified() => {}
        }
        cx.cancel(cx.agent_id()).unwrap();
        self.0.release.notify_one();
        let request = pending.await?;
        assert!(request.messages.iter().any(|m| m.text() == "summary"));
        assert!(session.history().iter().any(|m| m.text() == "summary"));
        assert_eq!(session.cx().turn(), 2);
        assert!(matches!(session.sample(request).await, Err(Error::Cancelled)));
        Ok(Arc::new(Message::assistant("settled")))
    }
}
#[tokio::test]
async fn cancellation_does_not_drop_preparation_and_durable_write_settles_before_sampling() {
    let inner = Arc::new(MemoryJournal::new());
    let journal = Arc::new(FaultJournal {
        inner: inner.clone(),
        mode: Failure::Pause,
        committed: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let harness = Harness::builder(journal.clone()).build();
    let h = harness
        .spawn(
            Agent::new(
                Arc::new(ScriptedProvider::new(vec![])),
                Arc::new(CancelDuringPreparation(journal)),
            )
            .instructions("trusted")
            .layer_context(Arc::new(ReplaceContext)),
        )
        .seed(seed())
        .execute()
        .await
        .unwrap();
    h.join().await.unwrap();
    assert!(h.snapshot().history.iter().any(|m| m.text() == "summary"));
    harness.shutdown().await;
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark(String);

impl CustomEvent for Mark {
    const KIND: &'static str = "checkpoints.mark";
}

/// The marks in `records`, and the type of the first record.
async fn marks(records: BoxStream<'static, Result<Record>>) -> (Vec<String>, String) {
    let records: Vec<Record> = records.try_collect().await.unwrap();
    let marks = records.iter().filter_map(Record::custom::<Mark>).map(|m| m.unwrap().0).collect();
    let first = serde_json::to_value(&*records[0].event).unwrap();
    (marks, first["event"].as_str().unwrap().into())
}

/// Records a mark before and after a checkpoint. Resumed, it reads them back.
struct MarksAroundACheckpoint;

#[async_trait]
impl Policy for MarksAroundACheckpoint {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "MarksAroundACheckpoint".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let owned = |marks: &[&str]| marks.iter().map(|m| m.to_string()).collect::<Vec<_>>();
        if session.restored_len() == 0 {
            session.cx().record(&Mark("before".into())).await?;
            let whole = marks(session.records()).await;
            assert_eq!(whole.0, ["before"]);
            assert_eq!(marks(session.records_since_checkpoint()).await, whole);
            let replaced = replacement(session);
            session.checkpoint_context(replaced).await?;
            session.cx().record(&Mark("after".into())).await?;
        }
        assert_eq!(marks(session.records()).await.0, ["before", "after"]);
        let since = marks(session.records_since_checkpoint()).await;
        assert_eq!(since, (owned(&["after"]), "context_checkpoint".into()));
        Ok(Arc::new(Message::assistant("read")))
    }
}

#[tokio::test]
async fn a_policy_reads_its_records_since_the_checkpoint() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal).build();
    let agent = || {
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        Agent::new(provider, Arc::new(MarksAroundACheckpoint)).instructions("trusted")
    };
    let first = harness.spawn(agent()).seed(seed()).execute().await.unwrap();
    first.join().await.unwrap();
    let resumed = harness.resume(first.id(), agent()).execute().await.unwrap();
    resumed.join().await.unwrap();
    harness.shutdown().await;
}
