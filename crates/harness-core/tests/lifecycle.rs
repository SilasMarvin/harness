//! Agent and runtime lifecycle: dropping and shutting down the runtime, joining, the parent-child
//! lifetime rule, resuming with new input, and instructions.

mod common;

use std::num::NonZeroUsize;
use std::pin::pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use common::Gate;
use common::SOON;
use common::SlowTool;
use common::ToolLoop;
use common::UNKNOWN_OUTCOME;
use common::cap;
use common::provider;
use common::waiting;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::Thinking;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::render_text;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::drain_events;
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
    let handle = harness.spawn(idle()).execute().await.unwrap();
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
    let handle = harness.spawn(idle()).execute().await.unwrap();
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
    let parent = harness.spawn(parent).execute().await.unwrap();
    let child = parent.join().await.unwrap().text().parse().unwrap();

    drain_events(rx, 2, Duration::from_secs(3)).await;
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
    let root = harness.spawn(idle()).execute().await.unwrap();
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
    let first = first.execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let resumed = harness.resume(id, instructed("two", Some("be verbose"))).prompt("again");
    let resumed = resumed.execute().await.unwrap();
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
    let again = again.execute().await.unwrap();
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
    let first = first.execute().await.unwrap();
    first.join().await.unwrap();
    let resumed = harness.resume(first.id(), instructed("two", Some("be brief"))).prompt("again");
    let resumed = resumed.execute().await.unwrap();
    resumed.join().await.unwrap();
    assert_eq!(resumed.snapshot().history.len(), 5);
    assert!(checkpoints(&journal, first.id()).is_empty());
    harness.shutdown().await;
}

/// A provider binds its reasoning to all that came before it, the instructions first.
#[tokio::test(flavor = "multi_thread")]
async fn other_instructions_on_resume_take_out_the_reasoning_bound_to_the_earlier_ones() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let thinking =
        Thinking { text: "hm".into(), signature: Some("sig".into()), ..Default::default() };
    let reply = Message::new(Role::Assistant, vec![thinking.into(), Block::text("one")]);
    let seed = vec![Arc::new(Message::user("go")), Arc::new(reply)];
    let first = harness.spawn(instructed("two", Some("be brief"))).seed(seed).prompt("again");
    let first = first.execute().await.unwrap();
    first.join().await.unwrap();
    let content = |handle: &AgentHandle| handle.snapshot().history[2].content.clone();
    for (instructions, blocks) in [("be brief", 2), ("be verbose", 1)] {
        let agent = instructed("more", Some(instructions));
        let resumed = harness.resume(first.id(), agent).prompt("again").execute().await.unwrap();
        resumed.join().await.unwrap();
        assert_eq!(content(&resumed).len(), blocks, "{instructions}");
    }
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
    let first = harness.spawn(instructed("one", None)).prompt("go").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ReportLastReply))
        .instructions("be brief");
    let resumed = harness.resume(id, agent.clone()).execute().await.unwrap();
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

    let again = harness.resume(id, agent).execute().await.unwrap();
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
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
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
    main.send(id, vec![Block::text("hi")]).unwrap();
    drop(clone);
    let err = main.close_inbox(id).unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_reports_in_flight_tool_calls_as_unknown_outcome() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(cap(64));
    let provider = Arc::new(ScriptedProvider::new(vec![Step::tool_use("c1", "slow", json!({}))]));
    let agent = Agent::new(provider, Arc::new(ToolLoop))
        .tool(Arc::new(SlowTool { delay: Duration::from_secs(60) }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    while !matches!(&*events.recv().await.unwrap(), Event::ToolCallStarted(_)) {}
    harness.shutdown().await;

    let history = harness_testing::transcript(
        journal.records().into_iter().filter(|r| r.event.agent() == Some(id)),
    );
    let result = history.last().unwrap().content[0].as_tool_result().cloned();
    let result = result.expect("the dispatch's tool message is journaled");
    assert_eq!((render_text(&result.content).as_str(), result.is_error), (UNKNOWN_OUTCOME, true));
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
            input_schema: json!({"type": "object"}),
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
            Step::tool_use("toolu_7", "spawn", json!({})),
            Step::text("done"),
        ]));
        let parent =
            Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(SpawnTool { detached }));
        let parent = harness.spawn(parent).prompt("go").execute().await.unwrap();
        parent.join().await.unwrap();
        let tool_message = provider.requests()[1].messages.last().unwrap().clone();
        let result = tool_message.content[0].as_tool_result().unwrap();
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
    let handle = harness.spawn(agent).execute().await.unwrap();
    handle.join().await.unwrap();
    let cx = rx.await.unwrap();
    assert_eq!(cx.cancel_cause(), None, "an agent that finished was not cancelled");
    harness.shutdown().await;
}

/// Takes one delivery, leaves it where it can still be answered, and finishes without replying.
struct TakeOne(Arc<std::sync::Mutex<Option<harness_core::Delivery>>>);

#[async_trait]
impl Policy for TakeOne {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "TakeOne".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        *self.0.lock().unwrap() = Some(session.recv().await?);
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_journaled_finished_before_a_requester_learns_it_stopped() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let taken = Arc::default();
    let policy = Arc::new(TakeOne(Arc::clone(&taken)));
    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), policy);
    let handle = harness.spawn(agent).execute().await.unwrap();
    let main = harness.endpoint();
    let result = main.request(handle.id(), harness_core::text_content("q"), Duration::MAX).await;
    assert!(taken.lock().unwrap().is_some(), "it could still be answered");
    assert!(matches!(result, Err(Error::NoReply(_))), "{result:?}");
    let finished = journal
        .events_of(handle.id())
        .iter()
        .any(|e| matches!(e.as_ref(), Event::AgentFinished(_)));
    assert!(finished, "so resuming the agent now journals after its AgentFinished");
    harness.shutdown().await;
}

/// Says that it started, waits for the agent's cancel, then fails as a tool that notices a cancel
/// does.
struct StopsOnCancel(Arc<tokio::sync::Notify>);

#[async_trait]
impl harness_core::DynTool for StopsOnCancel {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "wait".into(),
            description: "Wait for a cancel.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(&self, _input: serde_json::Value, cx: Cx) -> Result<ToolValue, ToolError> {
        self.0.notify_one();
        cx.cancel_token().cancelled().await;
        Err(Error::Cancelled.into())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_stops_itself_on_shutdown_is_journaled_unknown_outcome() {
    for _ in 0..20 {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let provider =
            Arc::new(ScriptedProvider::new(vec![Step::tool_use("c1", "wait", json!({}))]));
        let started = Arc::new(tokio::sync::Notify::new());
        let agent =
            Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(StopsOnCancel(started.clone())));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let id = handle.id();
        started.notified().await;
        harness.shutdown().await;

        let records = journal.records().into_iter().filter(|r| r.event.agent() == Some(id));
        let history = harness_testing::transcript(records);
        let result = history.last().unwrap().content[0].as_tool_result();
        assert_eq!(render_text(&result.unwrap().content), UNKNOWN_OUTCOME);
    }
}

#[tokio::test]
async fn shutdown_returns_while_the_caller_holds_a_spawn_it_does_not_poll() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider([]), waiting());
    let mut spawn = pin!(harness.spawn(agent).execute());
    // What `select! { spawned = &mut spawn => .., () = stop => harness.shutdown().await }` does.
    assert!(futures::poll!(spawn.as_mut()).is_pending());
    let shutdown = tokio::time::timeout(SOON, harness.shutdown()).await;
    assert!(shutdown.is_ok(), "shutdown waits for a spawn that waits for its caller");
}

/// A journal whose loads never yield.
struct NeverLoads(MemoryJournal);

#[async_trait]
impl Journal for NeverLoads {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.0.append(events).await
    }
    fn load(&self, _: AgentId) -> BoxStream<'static, Result<Record>> {
        futures::stream::pending().boxed()
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

#[tokio::test]
async fn shutdown_returns_while_the_caller_holds_an_abandon_it_does_not_poll() {
    let harness = Harness::builder(Arc::new(NeverLoads(MemoryJournal::new()))).build();
    let mut abandon = pin!(harness.abandon(AgentId::new()));
    assert!(futures::poll!(abandon.as_mut()).is_pending());
    let shutdown = tokio::time::timeout(SOON, harness.shutdown()).await;
    assert!(shutdown.is_ok(), "shutdown waits for an abandon that waits for its caller");
}

#[test]
fn a_harness_dropped_outside_its_runtime_closes_endpoints_and_subscriptions() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (harness, endpoint, handle, mut events) = rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let endpoint = harness.endpoint();
        let events = harness.subscribe(cap(64));
        let agent = Agent::new(provider([]), waiting());
        let handle = harness.spawn(agent).execute().await.unwrap();
        (harness, endpoint, handle, events)
    });
    drop(harness);
    rt.block_on(async {
        let joined = tokio::time::timeout(SOON, handle.join()).await.expect("the agent stops");
        assert!(matches!(joined, Err(Error::ShutDown)), "{joined:?}");
        let received = tokio::time::timeout(Duration::from_secs(2), endpoint.recv()).await;
        let ended = async { while events.recv().await.is_ok() {} };
        let ended = tokio::time::timeout(Duration::from_secs(2), ended).await;
        assert!(
            received.is_ok() && ended.is_ok(),
            "endpoint closed: {}, subscription ended: {}",
            received.is_ok(),
            ended.is_ok()
        );
    });
}

#[tokio::test]
async fn a_shutdown_ends_what_waits_for_the_journal_to_load() {
    let harness = Harness::builder(Arc::new(NeverLoads(MemoryJournal::new()))).build();
    let resume = harness.resume(AgentId::new(), idle()).execute();
    let abandon = harness.abandon(AgentId::new());
    let ended = async {
        let shutdown = async {
            tokio::task::yield_now().await;
            harness.shutdown().await;
        };
        futures::join!(resume, abandon, shutdown)
    };
    let (resumed, abandoned, ()) = tokio::time::timeout(SOON, ended).await.expect("they end");
    assert!(matches!(resumed, Err(Error::ShutDown)));
    assert!(matches!(abandoned, Err(Error::ShutDown)));
}

/// Shuts its harness down as the read of an agent's records ends.
struct ShutsDown(Arc<MemoryJournal>, Arc<OnceLock<Harness>>);

#[async_trait]
impl Journal for ShutsDown {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.0.append(events).await
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        let harness = self.1.clone();
        let shutdown = futures::stream::once(async move {
            harness.get().unwrap().shutdown().now_or_never().expect("no agent runs");
        });
        self.0.load(agent).chain(shutdown.flat_map(|()| futures::stream::empty())).boxed()
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

#[tokio::test]
async fn a_shutdown_just_before_the_write_refuses_it() {
    for abandons in [true, false] {
        let journal = Arc::new(MemoryJournal::new());
        journal.fail_after(1);
        let crashes = Harness::builder(journal.clone()).build();
        let handle = crashes.spawn(idle()).execute().await.unwrap();
        handle.cancel();
        assert!(handle.join().await.is_err());
        journal.fail_after(usize::MAX);
        let built = Arc::new(OnceLock::new());
        let shuts_down = ShutsDown(journal.clone(), built.clone());
        let harness = built.get_or_init(|| Harness::builder(Arc::new(shuts_down)).build());
        let refused = match abandons {
            true => harness.abandon(handle.id()).await,
            false => harness.resume(handle.id(), idle()).execute().await.map(drop),
        };
        assert!(matches!(refused, Err(Error::ShutDown)), "{refused:?}");
        assert_eq!(journal.records().len(), 1);
    }
}

/// A spawn, a resume and an abandon, each held where it waits, once the shutdown has ended.
#[tokio::test]
async fn what_a_shutdown_overtakes_is_refused_and_journals_nothing() {
    let journal = Arc::new(MemoryJournal::new());
    let crashes = Harness::builder(journal.clone()).build();
    let mut open = Vec::new();
    for _ in 0..2 {
        journal.fail_after(1);
        let handle = crashes.spawn(idle()).execute().await.unwrap();
        handle.cancel();
        assert!(handle.join().await.is_err());
        open.push(handle.id());
        journal.fail_after(usize::MAX);
    }
    let journaled = journal.records().len();

    let gate = Gate::new();
    let harness = Harness::builder(Arc::new(LoadsHeld(journal.clone(), gate.clone())));
    let harness = harness.layer_spawn(Arc::new(SpawnsHeld(gate.clone()))).build();
    let mut spawn = harness.spawn(idle()).execute().boxed();
    let mut resume = harness.resume(open[0], idle()).execute().boxed();
    let mut abandon = harness.abandon(open[1]).boxed();
    assert!(futures::poll!(&mut spawn).is_pending());
    assert!(futures::poll!(&mut resume).is_pending());
    assert!(futures::poll!(&mut abandon).is_pending());
    tokio::time::timeout(SOON, harness.shutdown()).await.expect("it waits for none of them");
    for _ in 0..3 {
        gate.open();
    }
    assert!(matches!(spawn.await, Err(Error::ShutDown)));
    assert!(matches!(resume.await, Err(Error::ShutDown)));
    assert!(matches!(abandon.await, Err(Error::ShutDown)));
    assert_eq!(journal.records().len(), journaled);
}

/// A journal whose resumes read once `1` lets them through.
struct LoadsHeld(Arc<MemoryJournal>, Arc<Gate>);

#[async_trait]
impl Journal for LoadsHeld {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.0.append(events).await
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        let (gate, load) = (self.1.clone(), self.0.load(agent));
        futures::stream::once(async move { gate.hold().await })
            .flat_map(|()| futures::stream::empty())
            .chain(load)
            .boxed()
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

struct SpawnsHeld(Arc<Gate>);

#[async_trait]
impl Middleware<Spawn> for SpawnsHeld {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        self.0.hold().await;
        next.run(req).await
    }
}

/// Interrupts itself before anything is in its history, and reports whether it is interrupted.
struct InterruptedAtFirst;

#[async_trait]
impl Policy for InterruptedAtFirst {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "InterruptedAtFirst".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        if !session.is_interrupted() && session.restored_len() == 0 {
            session.cx().interrupt(session.cx().agent_id(), None)?;
            assert!(matches!(session.build_request().await, Err(Error::Interrupted)));
        }
        Ok(Arc::new(Message::assistant(session.is_interrupted().to_string())))
    }
}

/// `Agent::instructions`: given to an agent without a history on a resume, they are its first
/// message, and it does not read as interrupted any more.
#[tokio::test]
async fn instructions_given_on_resume_to_an_agent_without_a_history_are_its_first_message() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(provider([]), Arc::new(InterruptedAtFirst));
    let first = harness.spawn(agent.clone()).execute().await.unwrap();
    assert_eq!(first.join().await.unwrap().text(), "true");
    let instructed = agent.clone().instructions("be brief");
    for (agent, interrupted) in [(agent, "true"), (instructed, "false")] {
        let resumed = harness.resume(first.id(), agent).execute().await.unwrap();
        assert_eq!(resumed.join().await.unwrap().text(), interrupted);
    }
    assert!(checkpoints(&journal, first.id()).is_empty());
    let records: Vec<Record> = journal.load(first.id()).try_collect().await.unwrap();
    let history = harness_core::history(records).unwrap();
    assert_eq!(texts(&history), [(Role::System, "be brief".into())]);
    harness.shutdown().await;
}

/// Cancels an agent when it is woken.
struct CancelsOther(AgentHandle);

impl std::task::Wake for CancelsOther {
    fn wake(self: Arc<Self>) {
        self.0.cancel();
    }
}

/// A token of one agent wakes someone who cancels another, whose token is cancelled then too.
#[tokio::test]
async fn a_cancel_made_by_a_waker_of_another_agents_token_cancels_the_tokens_of_its_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let tokens = Arc::new(std::sync::Mutex::new(Vec::new()));
    let keep = tokens.clone();
    let waits = common::policy(move |session| {
        keep.lock().unwrap().push(session.cx().cancel_token());
        async move { session.recv().await.map(|_| Arc::new(Message::assistant("received"))) }
            .boxed()
    });
    let agent = Agent::new(provider([]), waits);
    let first = harness.spawn(agent.clone()).execute().await.unwrap();
    while tokens.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    let second = harness.spawn(agent).execute().await.unwrap();
    while tokens.lock().unwrap().len() < 2 {
        tokio::task::yield_now().await;
    }
    let tokens = std::mem::take(&mut *tokens.lock().unwrap());
    let waker = std::task::Waker::from(Arc::new(CancelsOther(second.clone())));
    let mut cancelled = pin!(tokens[0].cancelled());
    let mut cx = std::task::Context::from_waker(&waker);
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    first.cancel();
    assert!(tokens[0].is_cancelled() && tokens[1].is_cancelled());
    for handle in [first, second] {
        assert!(matches!(handle.join().await, Err(Error::Cancelled)));
    }
    harness.shutdown().await;
}
