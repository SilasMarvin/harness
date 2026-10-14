//! Agent and runtime lifecycle: dropping and shutting down the runtime, joining, the parent-child
//! lifetime rule, resuming with new input, and instructions.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::INTERRUPTED;
use common::SlowTool;
use common::ToolLoop;
use futures::StreamExt;
use harness_core::Agent;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::Text;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_core::ToolValue;
use harness_core::render_text;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::drain_bus;
use serde_json::json;

/// Runs until cancelled.
struct UntilCancelled;

#[async_trait]
impl Policy for UntilCancelled {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "UntilCancelled".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

fn idle() -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(UntilCancelled))
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_harness_stops_its_agents_as_shutdown_does() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let mut handle = harness.spawn(idle()).execute().await.unwrap();
    drop(harness);
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap();
    assert!(matches!(result, Err(Error::ShutDown)), "got: {result:?}");
    let ended = tokio::time::timeout(Duration::from_secs(3), events.collect::<Vec<_>>()).await;
    assert!(ended.is_ok(), "the subscription ends once the agents have stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscription_ends_with_the_last_event_after_shutdown() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let handle = harness.spawn(idle()).execute().await.unwrap();
    harness.shutdown().await;
    let received = tokio::time::timeout(Duration::from_secs(3), events.collect::<Vec<_>>())
        .await
        .expect("the subscription must end");
    let last = match received.last().unwrap().as_ref() {
        Event::AgentFinished(e) => Some(e),
        _ => None,
    };
    assert_eq!(last.map(|f| f.agent), Some(handle.id()), "AgentFinished is queued before the end");
    assert!(
        harness.subscribe(NonZeroUsize::new(1024).unwrap()).recv().await.is_err(),
        "a later subscription has already ended"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_abandoned_by_a_timeout_leaves_the_handle_usable() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut handle = harness.spawn(idle()).execute().await.unwrap();
    let waited = tokio::time::timeout(Duration::from_millis(20), handle.join()).await;
    assert!(waited.is_err(), "the agent runs until cancelled");

    handle.cancel();
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    assert!(matches!(handle.join().await, Err(Error::Cancelled)), "a second join repeats it");
    harness.shutdown().await;
}

/// Spawns an [`UntilCancelled`] sub-agent, detaches it, and returns at once.
struct SpawnAndReturn;

#[async_trait]
impl Policy for SpawnAndReturn {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SpawnAndReturn".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let child = session.cx().spawn(idle(), Lifetime::Agent).execute().await?;
        let id = child.id().to_string();
        drop(child);
        Ok(Arc::new(Message::assistant(id)))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sub_agents_are_cancelled_when_their_parent_finishes() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let parent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(SpawnAndReturn));
    let mut parent = harness.spawn(parent).execute().await.unwrap();
    let child = parent.join().await.unwrap().text().parse().unwrap();

    drain_bus(rx, 2, Duration::from_secs(3)).await;
    let events = journal.events_of(child);
    let finished = events.iter().find_map(|e| match e.as_ref() {
        Event::AgentFinished(e) => Some(e),
        _ => None,
    });
    let finished = finished.expect("the child finished without being joined or cancelled");
    assert_eq!(finished.cancel_cause, Some(CancelCause::ParentFinished));
    assert_eq!(finished.error.as_deref(), Some("cancelled"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_root_agent_outlives_the_code_that_spawned_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let parent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(SpawnAndReturn));
    harness.spawn(parent).execute().await.unwrap().join().await.unwrap();
    let mut root = harness.spawn(idle()).execute().await.unwrap();
    let waited = tokio::time::timeout(Duration::from_millis(20), root.join()).await;
    assert!(waited.is_err(), "nothing cancels a root agent but its own cancel or shutdown");
    harness.shutdown().await;
}

fn instructed(reply: &str, instructions: Option<&str>) -> Agent {
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new(vec![Step::text(reply)])), Arc::new(ToolLoop));
    match instructions {
        Some(instructions) => agent.instructions(instructions),
        None => agent,
    }
}

fn texts(messages: &[Arc<Message>]) -> Vec<(Role, String)> {
    messages.iter().map(|m| (m.role, m.text())).collect()
}

/// The messages of every context checkpoint journaled for `agent`.
fn checkpoints(journal: &MemoryJournal, agent: harness_core::AgentId) -> Vec<Vec<(Role, String)>> {
    let events = journal.events_of(agent);
    let checkpoints = events.iter().filter_map(|e| match e.as_ref() {
        Event::ContextCheckpoint(c) => Some(texts(&c.messages)),
        _ => None,
    });
    checkpoints.collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn instructions_head_a_new_history_and_changed_ones_are_applied_on_resume() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let first = harness.spawn(instructed("one", Some("be brief"))).prompt("go");
    let mut first = first.execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let resumed = harness.resume(id, instructed("two", Some("be verbose"))).prompt("again");
    let mut resumed = resumed.execute().await.unwrap();
    resumed.join().await.unwrap();
    let system = |text: &str| (Role::System, text.to_string());
    let (user, assistant) =
        (|t: &str| (Role::User, t.to_string()), |t: &str| (Role::Assistant, t.to_string()));
    let expected =
        [system("be verbose"), user("go"), assistant("one"), user("again"), assistant("two")];
    assert_eq!(texts(&resumed.snapshot().history), expected);
    assert_eq!(resumed.snapshot().turn, 2);
    assert_eq!(checkpoints(&journal, id), [[system("be verbose"), user("go"), assistant("one")]]);

    let again = harness.resume(id, instructed("three", None)).prompt("more");
    let mut again = again.execute().await.unwrap();
    again.join().await.unwrap();
    assert_eq!(texts(&again.snapshot().history[..5]), expected, "the checkpoint is what resumes");
    assert_eq!(checkpoints(&journal, id).len(), 1, "absent instructions journal nothing");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unchanged_instructions_journal_nothing_on_resume() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let first = harness.spawn(instructed("one", Some("be brief"))).prompt("go");
    let mut first = first.execute().await.unwrap();
    first.join().await.unwrap();
    let resumed = harness.resume(first.id(), instructed("two", Some("be brief"))).prompt("again");
    let mut resumed = resumed.execute().await.unwrap();
    resumed.join().await.unwrap();
    assert_eq!(resumed.snapshot().history.len(), 5);
    assert!(checkpoints(&journal, first.id()).is_empty());
    harness.shutdown().await;
}

/// Reports the stop reason of the latest reply it was resumed with.
struct ReportLastReply;

#[async_trait]
impl Policy for ReportLastReply {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ReportLastReply".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let stop = session.last_reply().map(|r| r.outcome.stop.clone());
        Ok(Arc::new(Message::assistant(format!("{stop:?}"))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn instructions_given_on_resume_to_an_agent_without_them_head_its_history() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut first = harness.spawn(instructed("one", None)).prompt("go").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ReportLastReply))
        .instructions("be brief");
    let mut resumed = harness.resume(id, agent.clone()).execute().await.unwrap();
    let kept = resumed.join().await.unwrap().text();
    assert_eq!(kept, "Some(EndTurn)", "the reply the history ends with is still its last reply");
    let history = texts(&resumed.snapshot().history);
    let expected = [
        (Role::System, "be brief".to_string()),
        (Role::User, "go".to_string()),
        (Role::Assistant, "one".to_string()),
    ];
    assert_eq!(history, expected);
    assert_eq!(checkpoints(&journal, id), vec![expected.to_vec()]);

    let mut again = harness.resume(id, agent).execute().await.unwrap();
    assert_eq!(again.join().await.unwrap().text(), "Some(EndTurn)", "and after a later resume");
    assert_eq!(checkpoints(&journal, id).len(), 1);
    harness.shutdown().await;
}

/// Runs `inner`, then appends a note to the history it leaves.
struct Noted<P>(P);

#[async_trait]
impl<P: Policy> Policy for Noted<P> {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Noted".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let answer = self.0.run(session).await?;
        session.push(Message::user("noted")).await?;
        Ok(answer)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrapping_policy_acts_on_the_session_after_the_inner_policy_returns() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("answer")]));
    let agent = Agent::new(provider, Arc::new(Noted(ToolLoop)));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "answer");
    let history = harness_testing::transcript(
        journal.records().into_iter().filter(|r| r.event.agent() == Some(handle.id())),
    );
    let texts: Vec<String> = history.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["go", "answer", "noted"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_for_test_cx_unregisters_when_its_last_clone_drops() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let cx = Cx::for_test(&harness);
    let id = cx.agent_id();
    let clone = cx.clone();
    drop(cx);
    main.send(id, vec![Box::new(Text { text: "hi".into() })]).unwrap();
    drop(clone);
    let err = main.close(id).unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_reports_in_flight_tool_calls_as_interrupted() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(vec![Step::tool_call("c1", "slow", json!({}))]));
    let agent = Agent::new(provider, Arc::new(ToolLoop))
        .tool(Arc::new(SlowTool { delay: Duration::from_secs(60) }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    tokio::time::sleep(Duration::from_millis(50)).await;
    harness.shutdown().await;

    let history = harness_testing::transcript(
        journal.records().into_iter().filter(|r| r.event.agent() == Some(id)),
    );
    let result = history.last().unwrap().content[0].as_any().downcast_ref::<ToolResult>().cloned();
    let result = result.expect("the dispatch's tool message is journaled");
    assert_eq!((render_text(&result.content).as_str(), result.is_error), (INTERRUPTED, true));
}

/// A tool that spawns an [`UntilCancelled`] sub-agent, detached if `detached`, and returns its id.
struct SpawnTool {
    detached: bool,
}

#[async_trait]
impl harness_core::DynTool for SpawnTool {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "spawn".into(),
            description: "Start a helper.".into(),
            schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(&self, _input: serde_json::Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let lifetime = if self.detached { Lifetime::Detached } else { Lifetime::Call };
        let child = cx.spawn(idle(), lifetime).execute().await?;
        Ok(ToolValue::text(child.id().to_string()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detached_sub_agent_outlives_its_parent_and_names_the_tool_use_that_spawned_it() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    for detached in [false, true] {
        let provider = Arc::new(ScriptedProvider::new(vec![
            Step::tool_call("toolu_7", "spawn", json!({})),
            Step::text("done"),
        ]));
        let parent =
            Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(SpawnTool { detached }));
        let mut parent = harness.spawn(parent).prompt("go").execute().await.unwrap();
        parent.join().await.unwrap();
        let tool_message = provider.requests()[1].messages.last().unwrap().clone();
        let result = tool_message.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
        let child: harness_core::AgentId = render_text(&result.content).parse().unwrap();

        let spawned = journal.events_of(child);
        let Event::AgentSpawned(spawned) = spawned[0].as_ref() else { panic!("{:?}", spawned[0]) };
        assert_eq!(spawned.tool_use.as_deref(), Some("toolu_7"));
        assert_eq!(spawned.lineage.parent(), Some(parent.id()));

        tokio::time::sleep(Duration::from_millis(50)).await;
        let finished =
            journal.events_of(child).iter().any(|e| matches!(e.as_ref(), Event::AgentFinished(_)));
        assert_eq!(finished, !detached, "only the attached child stops with its parent");
    }
    harness.shutdown().await;
}

/// Hands its `Cx` out, then returns.
struct LeakCx(tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<Cx>>>);

#[async_trait]
impl Policy for LeakCx {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "LeakCx".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let sender = self.0.lock().await.take().unwrap();
        let _ = sender.send(session.cx().clone());
        Ok(Arc::new(Message::assistant("done")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finishing_cancels_an_agents_children_but_not_the_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(Vec::new())),
        Arc::new(LeakCx(tokio::sync::Mutex::new(Some(tx)))),
    );
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    handle.join().await.unwrap();
    let cx = rx.await.unwrap();
    assert_eq!(cx.cancel_cause(), None, "an agent that finished was not cancelled");
    harness.shutdown().await;
}

/// Takes one delivery and finishes without replying.
struct TakeOne;

#[async_trait]
impl Policy for TakeOne {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "TakeOne".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.recv().await?;
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_journaled_finished_before_a_requester_learns_it_stopped() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(TakeOne));
    let handle = harness.spawn(agent).execute().await.unwrap();
    let main = harness.endpoint();
    let result = main.request(handle.id(), harness_core::text_content("q"), Duration::MAX).await;
    assert!(matches!(result, Err(Error::NoReply(_))), "{result:?}");
    let finished = journal
        .events_of(handle.id())
        .iter()
        .any(|e| matches!(e.as_ref(), Event::AgentFinished(_)));
    assert!(finished, "so resuming the agent now journals after its AgentFinished");
    harness.shutdown().await;
}

/// Waits for the agent's cancel, then fails as a tool that notices a cancel does.
struct StopsOnCancel;

#[async_trait]
impl harness_core::DynTool for StopsOnCancel {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "wait".into(),
            description: "Wait for a cancel.".into(),
            schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(&self, _input: serde_json::Value, cx: Cx) -> Result<ToolValue, ToolError> {
        cx.cancel_token().cancelled().await;
        Err(Error::Cancelled.into())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_stops_itself_on_shutdown_is_journaled_interrupted() {
    for _ in 0..20 {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let provider =
            Arc::new(ScriptedProvider::new(vec![Step::tool_call("c1", "wait", json!({}))]));
        let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(StopsOnCancel));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let id = handle.id();
        tokio::time::sleep(Duration::from_millis(10)).await;
        harness.shutdown().await;

        let records = journal.records().into_iter().filter(|r| r.event.agent() == Some(id));
        let history = harness_testing::transcript(records);
        let result = history.last().unwrap().content[0].as_any().downcast_ref::<ToolResult>();
        assert_eq!(render_text(&result.unwrap().content), INTERRUPTED);
    }
}
