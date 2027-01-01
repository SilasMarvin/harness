//! Core guarantees: durable events are journaled before the agent proceeds, every subscription
//! sees each agent's events in order and ends after shutdown queues the last of them, cancellation
//! leaves valid history, and resume continues the same agent.

mod common;

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::SlowTool;
use common::ToolLoop;
use common::ToolLoopAt;
use common::UNKNOWN_OUTCOME;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Session;
use harness_core::ToolResult;
use harness_core::event::AgentSpawned;
use harness_core::event::ContextCheckpoint;
use harness_core::event::MessageAppended;
use harness_core::is_open;
use harness_core::render_text;
use harness_core::text_content;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::json;

/// The event's tag, with the role appended for `message_appended`.
fn label(ev: &Event) -> String {
    match ev {
        Event::MessageAppended(m) => {
            format!("message_appended:{:?}", m.message.role).to_lowercase()
        }
        _ => ev.tag().to_string(),
    }
}

fn labels(events: &[Arc<Event>]) -> Vec<String> {
    events.iter().map(|e| label(e)).collect()
}

/// Every event a subscription yielded, as `(agent, label)`.
struct Log {
    seen: Vec<(Option<AgentId>, String)>,
}

impl Log {
    /// Receive `events` on a task of its own until the subscription ends, sleeping `delay` after
    /// each event.
    fn record(mut events: Events, delay: Duration) -> tokio::task::JoinHandle<Log> {
        tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Ok(ev) = events.recv().await {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                seen.push((ev.agent(), label(&ev)));
            }
            Log { seen }
        })
    }

    fn of(&self, agent: AgentId) -> Vec<String> {
        self.seen.iter().filter(|(a, _)| *a == Some(agent)).map(|(_, l)| l.clone()).collect()
    }
}

/// Waits on its inbox until it closes or the agent is cancelled.
struct WaitForever;

#[async_trait]
impl Policy for WaitForever {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "WaitForever".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        loop {
            session.recv().await?;
        }
    }
}

fn tool_agent(provider: Arc<ScriptedProvider>) -> Agent {
    Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(EchoTool))
}

fn two_echo_calls() -> Vec<Step> {
    vec![
        Step::tool_uses(vec![
            ("a", "echo", json!({"text": "1"})),
            ("b", "echo", json!({"text": "2"})),
        ]),
        Step::text("done"),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_events_are_journaled_in_order_and_telemetry_is_not() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness
        .spawn(tool_agent(Arc::new(ScriptedProvider::new(two_echo_calls()))))
        .prompt("go")
        .execute()
        .await
        .unwrap();
    let id = handle.id();
    handle.join().await.unwrap();

    assert_eq!(
        labels(&journal.events_of(id)),
        vec![
            "agent_spawned",
            "message_appended:user",
            "message_appended:assistant",
            "model_call_completed",
            "message_appended:tool",
            "message_appended:tool",
            "message_appended:assistant",
            "model_call_completed",
            "agent_finished",
        ]
    );
    let seqs: Vec<u64> = journal.records().iter().map(|r| r.seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "sequence numbers increase: {seqs:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_fails_when_agent_spawned_cannot_be_journaled() {
    let journal = Arc::new(MemoryJournal::new());
    journal.fail_after(0);
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("unreachable")]));
    let result = harness.spawn(tool_agent(provider.clone())).prompt("go").execute().await;
    assert!(matches!(result, Err(Error::Journal(_))), "got: {:?}", result.err());
    assert_eq!(provider.calls(), 0);
    assert!(journal.records().is_empty());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_message_write_fails_the_agent_before_its_next_step() {
    let journal = Arc::new(MemoryJournal::new());
    // The spawn batch succeeds; journaling the first assistant message fails.
    journal.fail_after(1);
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(two_echo_calls()));
    let handle = harness.spawn(tool_agent(provider.clone())).prompt("go").execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(result, Err(Error::Journal(_))), "got: {:?}", result.map(|m| m.text()));
    assert_eq!(provider.calls(), 1, "the agent stops at the failed write");
    harness.shutdown().await;
}

/// A journal another process has taken over: it takes a spawn, and refuses every other append with
/// the error it would refuse a start with.
struct TakenOver(MemoryJournal, fn(AgentId) -> Error);

#[async_trait]
impl Journal for TakenOver {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        match &*events[0] {
            Event::AgentSpawned(_) => self.0.append(events).await,
            event => Err(self.1(event.agent().unwrap())),
        }
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.0.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

#[tokio::test]
async fn a_failed_write_that_starts_no_agent_is_a_journal_error_whatever_it_failed_with() {
    for refusal in [Error::StaleResume, Error::AlreadyJournaled] {
        let memory = MemoryJournal::new();
        let open = crashed_run(&memory, vec![Message::user("go")]).await;
        let harness = Harness::builder(Arc::new(TakenOver(memory, refusal))).build();
        let pushes = common::policy(|session| {
            async move {
                let pushed = session.push(Message::user("more")).await;
                assert!(matches!(pushed, Err(Error::Journal(_))), "{pushed:?}");
                pushed.map(|()| unreachable!())
            }
            .boxed()
        });
        let agent = Agent::new(common::provider([]), pushes);
        let handle = harness.spawn(agent).execute().await.unwrap();
        let joined = handle.join().await;
        assert!(matches!(joined, Err(Error::Journal(_))), "{joined:?}");
        let abandoned = harness.abandon(open).await;
        assert!(matches!(abandoned, Err(Error::Journal(_))), "{abandoned:?}");
    }
}

/// A journal that takes an agent's start, and then answers each of its appends with the next error.
struct Refuses(MemoryJournal, Mutex<VecDeque<Answer>>);

/// How [`Refuses`] answers an append.
#[derive(Clone, Copy, Debug)]
enum Answer {
    Taken,
    /// The storage cannot be reached.
    Down,
    /// The agent is another runtime's.
    Held,
}

#[async_trait]
impl Journal for Refuses {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        if matches!(&*events[0], Event::AgentSpawned(spawned) if !spawned.resumed) {
            return self.0.append(events).await;
        }
        let answer = self.1.lock().unwrap().pop_front().expect("an append too many");
        match answer {
            Answer::Taken => self.0.append(events).await,
            Answer::Down => Err(Error::Journal("down".into())),
            Answer::Held => Err(Error::HeldElsewhere(events[0].agent().unwrap())),
        }
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.0.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

/// An agent whose push fails still writes its finish, and either may be what finds the agent taken.
#[tokio::test]
async fn an_agent_another_runtime_took_says_so_and_a_failed_storage_does_not() {
    use Answer::*;
    for (answers, held) in [
        (vec![Held, Held], true),
        (vec![Held, Down], true),
        (vec![Down, Held], true),
        (vec![Taken, Held], true),
        (vec![Down, Down], false),
        (vec![Taken, Down], false),
    ] {
        // Whether the policy goes on to fail with the push's error or one of its own.
        for passes_on in [true, false] {
            let journal = Refuses(MemoryJournal::new(), Mutex::new(answers.clone().into()));
            let harness = Harness::builder(Arc::new(journal)).build();
            let pushes = common::policy(move |session| {
                async move {
                    let pushed = session.push(Message::user("more")).await;
                    match pushed {
                        Err(error) if passes_on => Err(error),
                        Err(_) => Err(Error::Failed("could not push".into())),
                        Ok(()) if passes_on => Ok(Arc::new(Message::assistant("done"))),
                        Ok(()) => Err(Error::Failed("something else".into())),
                    }
                }
                .boxed()
            });
            let agent = Agent::new(common::provider([]), pushes);
            let handle = harness.spawn(agent).execute().await.unwrap();
            let id = handle.id();
            let joined = handle.join().await;
            let as_expected = match &joined {
                Err(Error::HeldElsewhere(agent)) => held && *agent == id,
                Err(Error::Journal(_)) => !held,
                _ => false,
            };
            assert!(as_expected, "{answers:?}, {passes_on}: {joined:?}");
            harness.shutdown().await;
        }
    }
}

#[tokio::test]
async fn a_resume_or_an_abandon_of_an_agent_another_runtime_runs_says_so() {
    let memory = MemoryJournal::new();
    let open = crashed_run(&memory, vec![Message::user("go")]).await;
    let answers = Mutex::new([Answer::Held, Answer::Held].into());
    let harness = Harness::builder(Arc::new(Refuses(memory, answers))).build();
    let resumed = harness.resume(open, tool_agent(common::provider([]))).execute().await.err();
    assert!(matches!(resumed, Some(Error::HeldElsewhere(id)) if id == open), "{resumed:?}");
    let abandoned = harness.abandon(open).await;
    assert!(matches!(abandoned, Err(Error::HeldElsewhere(id)) if id == open), "{abandoned:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_finish_write_surfaces_through_join() {
    let journal = Arc::new(MemoryJournal::new());
    // Spawn batch and the assistant message succeed; `AgentFinished` fails.
    journal.fail_after(2);
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("hi")]));
    let handle = harness.spawn(tool_agent(provider)).prompt("go").execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(result, Err(Error::Journal(_))), "got: {:?}", result.map(|m| m.text()));
    harness.shutdown().await;
}

/// Returns a message it never appends to its history.
struct ReturnsUnappended;

#[async_trait]
impl Policy for ReturnsUnappended {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ReturnsUnappended".into()
    }

    async fn run(&self, _session: &mut Session) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::assistant("not in the history")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_finished_records_the_returned_message() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ReturnsUnappended));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let events = journal.events_of(id);
    let finished = events
        .iter()
        .find_map(|e| match e.as_ref() {
            Event::AgentFinished(e) => Some(e),
            _ => None,
        })
        .unwrap();
    let message = finished.message.as_ref().expect("the returned message is journaled");
    assert_eq!(message.text(), "not in the history");
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_see_each_agents_events_in_order() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let log = Log::record(harness.subscribe(NonZeroUsize::new(1024).unwrap()), Duration::ZERO);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let agent = tool_agent(Arc::new(ScriptedProvider::new(two_echo_calls())));
        handles.push(harness.spawn(agent).prompt("go").execute().await.unwrap());
    }
    let ids: Vec<AgentId> = handles.iter().map(|h| h.id()).collect();
    for handle in handles {
        handle.join().await.unwrap();
    }
    harness.shutdown().await;
    let log = log.await.unwrap();

    for id in ids {
        let seen = log.of(id);
        let expected = [
            "agent_spawned",
            "message_appended:user",
            "model_call_started",
            "model_attempt_started",
            "message_appended:assistant",
            "model_call_completed",
            "tool_call_started",
            "tool_call_started",
            "message_appended:tool",
            "tool_call_completed",
            "message_appended:tool",
            "tool_call_completed",
            "model_call_started",
            "model_attempt_started",
            "message_appended:assistant",
            "model_call_completed",
            "agent_finished",
        ];
        assert_eq!(seen, expected, "agent {id}");

        let durable: Vec<String> = seen
            .into_iter()
            .filter(|l| {
                l.starts_with("message_appended")
                    || l.starts_with("agent_")
                    || l == "model_call_completed"
            })
            .collect();
        assert_eq!(durable, labels(&journal.events_of(id)), "journal order for {id}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_queues_every_agents_last_event_then_ends_subscriptions() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let log =
        Log::record(harness.subscribe(NonZeroUsize::new(1024).unwrap()), Duration::from_millis(2));

    let mut ids = Vec::new();
    for _ in 0..3 {
        let agent = tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("hi")])));
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        ids.push(handle.id());
        drop(handle);
    }
    let waiter = harness
        .spawn(Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(WaitForever)))
        .prompt("wait")
        .execute()
        .await
        .unwrap();
    ids.push(waiter.id());

    tokio::time::timeout(Duration::from_secs(5), harness.shutdown())
        .await
        .expect("shutdown cancels the waiting agent instead of hanging");
    let log = tokio::time::timeout(Duration::from_secs(5), log)
        .await
        .expect("the subscription ends after its queued events")
        .unwrap();

    for id in &ids {
        assert_eq!(log.of(*id).last().map(String::as_str), Some("agent_finished"), "agent {id}");
        let journaled = journal.events_of(*id);
        assert!(matches!(journaled.last().unwrap().as_ref(), Event::AgentFinished(_)));
    }
    let stopped = journal.events_of(waiter.id()).last().unwrap().clone();
    let Event::AgentFinished(stopped) = stopped.as_ref() else { panic!("{:?}", stopped) };
    assert_eq!(stopped.error.as_deref(), Some(Error::ShutDown.to_string().as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_mid_dispatch_leaves_valid_history_for_resume() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let provider = Arc::new(ScriptedProvider::new(vec![Step::tool_uses(vec![
        ("fast", "echo", json!({"text": "x"})),
        ("stuck", "slow", json!({})),
    ])]));
    let agent = tool_agent(provider).tool(Arc::new(SlowTool { delay: Duration::from_secs(30) }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let ev = rx.recv().await.unwrap();
            if matches!(&*ev, Event::ToolCallCompleted(c) if c.tool_use == "fast") {
                break;
            }
        }
    })
    .await
    .expect("the fast call completes");
    handle.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "got: {:?}", result.map(|m| m.text()));

    let history = harness_testing::transcript(
        journal.records().into_iter().filter(|r| r.event.agent() == Some(id)),
    );
    let results: Vec<(String, String, bool)> = history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(Block::as_tool_result)
        .map(|r| (r.id.clone(), render_text(&r.content), r.is_error))
        .collect();
    assert_eq!(
        results,
        vec![
            ("fast".to_string(), "echoed: x".to_string(), false),
            ("stuck".to_string(), "cancelled".to_string(), true),
        ]
    );

    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("resumed")]));
    let resumed = harness.resume(id, tool_agent(provider.clone())).execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "resumed");
    let first = &provider.requests()[0].messages;
    assert_eq!(first.len(), 4, "user, tool uses, two individual results");
    check_tool_pairing(first).unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_before_a_call_starts_still_answers_it() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(64).unwrap());
    let provider = Arc::new(ScriptedProvider::new(vec![Step::tool_uses(vec![
        ("stuck", "slow", json!({})),
        ("queued", "echo", json!({"text": "never"})),
    ])]));
    let agent = Agent::new(provider, Arc::new(ToolLoopAt(NonZeroUsize::MIN)))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(SlowTool { delay: Duration::from_secs(30) }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    while !matches!(&*events.recv().await.unwrap(), Event::ToolCallStarted(_)) {}
    handle.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "got: {:?}", result.map(|m| m.text()));

    let history = harness_testing::transcript(
        journal.records().into_iter().filter(|r| r.event.agent() == Some(id)),
    );
    check_tool_pairing(&history).unwrap();
    let results: Vec<(String, String)> = history
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(Block::as_tool_result)
        .map(|r| (r.id.clone(), render_text(&r.content)))
        .collect();
    assert_eq!(
        results,
        vec![("stuck".into(), "cancelled".into()), ("queued".into(), "cancelled".into())]
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_during_a_model_call_appends_no_message() {
    let hang = ScriptedProvider::new([Step::text("").stall_after(0)]);
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness
        .spawn(Agent::new(Arc::new(hang), Arc::new(ToolLoop)))
        .prompt("go")
        .execute()
        .await
        .unwrap();
    let id = handle.id();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "got: {:?}", result.map(|m| m.text()));
    assert_eq!(
        labels(&journal.events_of(id)),
        vec!["agent_spawned", "message_appended:user", "model_attempt_discarded", "agent_finished"]
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_keeps_the_id_and_a_second_resume_sees_everything() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let first = harness
        .spawn(tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("one")]))))
        .prompt("go")
        .execute()
        .await
        .unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let second = harness
        .resume(id, tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("two")]))))
        .execute()
        .await
        .unwrap();
    assert_eq!(second.id(), id);
    second.join().await.unwrap();

    let third_provider = Arc::new(ScriptedProvider::new(vec![Step::text("three")]));
    let third = harness.resume(id, tool_agent(third_provider.clone())).execute().await.unwrap();
    assert_eq!(third.id(), id);
    third.join().await.unwrap();

    let seen: Vec<String> =
        third_provider.requests()[0].messages.iter().map(|m| m.text()).collect();
    assert_eq!(seen, vec!["go", "one", "two"]);

    let events = journal.events_of(id);
    assert_eq!(
        labels(&events),
        vec![
            "agent_spawned",
            "message_appended:user",
            "message_appended:assistant",
            "model_call_completed",
            "agent_finished",
            "agent_spawned",
            "message_appended:assistant",
            "model_call_completed",
            "agent_finished",
            "agent_spawned",
            "message_appended:assistant",
            "model_call_completed",
            "agent_finished",
        ],
        "resumes do not re-journal history"
    );
    let resumed: Vec<bool> = events
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::AgentSpawned(e) => Some(e),
            _ => None,
        })
        .map(|s| s.resumed)
        .collect();
    assert_eq!(resumed, vec![false, true, true]);
    harness.shutdown().await;
}

/// Answers with its agent's name, or `unnamed`.
struct SayName;

#[async_trait]
impl Policy for SayName {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SayName".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::assistant(session.cx().agent_name().unwrap_or("unnamed"))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_spawn_journals_the_name_it_was_given() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = || Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(SayName));

    let first = harness.spawn(agent().name("scout")).execute().await.unwrap();
    assert_eq!(first.join().await.unwrap().text(), "scout");
    let id = first.id();
    let renamed = harness.resume(id, agent().name("lead")).execute().await.unwrap();
    assert_eq!(renamed.join().await.unwrap().text(), "lead");
    let unnamed = harness.resume(id, agent()).execute().await.unwrap();
    assert_eq!(unnamed.join().await.unwrap().text(), "unnamed");

    let names: Vec<Option<String>> = journal
        .events_of(id)
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::AgentSpawned(e) => Some(e),
            _ => None,
        })
        .map(|s| s.name.clone())
        .collect();
    assert_eq!(names, vec![Some("scout".into()), Some("lead".into()), None]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_fails_for_a_running_or_unknown_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let waiter = || Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(WaitForever));
    let running = harness.spawn(waiter()).prompt("wait").execute().await.unwrap();

    let result = harness.resume(running.id(), waiter()).execute().await;
    assert!(
        matches!(result, Err(Error::DuplicateAgent(got)) if got == running.id()),
        "got: {:?}",
        result.err()
    );

    let unknown = AgentId::new();
    let result = harness.resume(unknown, waiter()).execute().await;
    assert!(
        matches!(result, Err(Error::NotJournaled(got)) if got == unknown),
        "got: {:?}",
        result.err()
    );

    harness.shutdown().await;

    let unjournaled = Harness::builder(Arc::new(NoopJournal)).build();
    let handle =
        unjournaled.spawn(tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("x")]))));
    let handle = handle.prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();
    let result = unjournaled.resume(id, waiter()).execute().await;
    assert!(matches!(result, Err(Error::NotJournaled(_))), "without a journal: {:?}", result.err());
    unjournaled.shutdown().await;
}

/// Rejects every spawn.
struct Reject;

#[async_trait]
impl harness_core::middleware::Middleware<harness_core::middleware::Spawn> for Reject {
    async fn handle(
        &self,
        _req: harness_core::middleware::SpawnReq,
        _next: harness_core::middleware::Next<harness_core::middleware::Spawn>,
    ) -> Result<harness_core::AgentHandle> {
        Err(Error::InvalidSpawn("rejected".into()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_resume_releases_the_id() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = || tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("x")])));
    let handle = harness.spawn(agent()).prompt("go").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();

    let rejected = agent().layer_spawn(Arc::new(Reject));
    let result = harness.resume(id, rejected).execute().await;
    assert!(matches!(result, Err(Error::InvalidSpawn(_))), "got: {:?}", result.err());
    let err = harness.endpoint().close_inbox(id).unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "got: {err:?}");

    let resumed = harness.resume(id, agent()).execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "x");
    harness.shutdown().await;
}

/// Waits until its inbox is closed, then appends its last message and returns it.
struct LastWord;

#[async_trait]
impl Policy for LastWord {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "LastWord".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        loop {
            match session.recv().await {
                Ok(_) => {}
                Err(Error::Closed) => break,
                Err(e) => return Err(e),
            }
        }
        let last = Arc::new(Message::assistant("last word"));
        session.push(last.clone()).await?;
        Ok(last)
    }
}

/// Answers with its history's texts, joined by `|`.
struct Recite;

#[async_trait]
impl Policy for Recite {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Recite".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let texts: Vec<String> = session.history().iter().map(|m| m.text()).collect();
        Ok(Arc::new(Message::assistant(texts.join("|"))))
    }
}

/// Holds each spawn until released, after saying it has arrived.
#[derive(Default)]
struct Gate {
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl harness_core::middleware::Middleware<harness_core::middleware::Spawn> for Gate {
    async fn handle(
        &self,
        req: harness_core::middleware::SpawnReq,
        next: harness_core::middleware::Next<harness_core::middleware::Spawn>,
    ) -> Result<harness_core::AgentHandle> {
        self.arrived.notify_one();
        self.release.notified().await;
        next.run(req).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_that_read_before_another_runtime_wrote_journals_nothing() {
    let journal = Arc::new(MemoryJournal::new());
    let first = Harness::builder(journal.clone()).build();
    let second = Harness::builder(journal.clone()).build();
    let provider = || Arc::new(ScriptedProvider::new(Vec::new()));
    let running = first
        .spawn(Agent::new(provider(), Arc::new(LastWord)))
        .prompt("hello")
        .execute()
        .await
        .unwrap();
    let id = running.id();

    let gate = Arc::new(Gate::default());
    let stale = Agent::new(provider(), Arc::new(Recite)).layer_spawn(gate.clone());
    let resume = tokio::spawn(async move {
        let result = second.resume(id, stale).prompt("again").execute().await;
        (second, result.map(|_| ()))
    });
    gate.arrived.notified().await;
    first.endpoint().close_inbox(id).unwrap();
    running.join().await.unwrap();
    let finished = journal.records();
    assert!(!harness_core::is_open(finished.clone()));
    gate.release.notify_one();
    let (second, result) = resume.await.unwrap();
    assert!(matches!(&result, Err(Error::StaleResume(a)) if *a == id), "got: {result:?}");
    assert_eq!(journal.records(), finished, "the agent stays finished");

    let fresh = Agent::new(provider(), Arc::new(Recite));
    let fresh = second.resume(id, fresh).execute().await.unwrap();
    assert_eq!(fresh.join().await.unwrap().text(), "hello|last word");
    let Event::AgentSpawned(spawned) = &*journal.records()[finished.len()].event else { panic!() };
    assert_eq!(spawned.after, finished.last().map(|r| r.seq), "the newest record it read");
    let Event::AgentSpawned(first_spawn) = &*finished[0].event else { panic!() };
    assert_eq!(first_spawn.after, None, "a new agent read nothing");
    first.shutdown().await;
    second.shutdown().await;
}

#[tokio::test]
async fn a_resume_and_its_input_are_one_append() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = || Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(Recite));
    let first = harness.spawn(agent()).prompt("hello").execute().await.unwrap();
    first.join().await.unwrap();
    let before = journal.records().len();

    journal.fail_after(0);
    let result = harness.resume(first.id(), agent()).prompt("again").execute().await;
    assert!(matches!(result.map(|_| ()), Err(Error::Journal(_))));
    assert_eq!(journal.records().len(), before);

    journal.fail_after(1);
    harness.resume(first.id(), agent()).prompt("again").execute().await.unwrap();
    let resumed: Vec<_> =
        journal.events_of(first.id())[before..].iter().map(|e| label(e)).collect();
    assert_eq!(resumed[0], "agent_spawned");
    assert_eq!(resumed.len(), 2, "its spawn and its prompt: {resumed:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_agents_are_unreachable_by_id() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    for _ in 0..20 {
        let handle = harness
            .spawn(tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("x")]))))
            .prompt("go")
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        let err = main.close_inbox(handle.id()).unwrap_err();
        assert!(matches!(err, Error::Unreachable(_)), "got: {err:?}");
    }
    harness.shutdown().await;
}

fn tool_uses(ids: &[&str]) -> Message {
    let content = ids
        .iter()
        .map(|id| {
            harness_core::Block::ToolUse(harness_core::ToolUse {
                id: (*id).into(),
                name: "echo".into(),
                input: json!({}),
            })
        })
        .collect();
    Message::new(harness_core::Role::Assistant, content)
}

fn answered(ids: &[&str]) -> Message {
    let results = ids
        .iter()
        .map(|id| ToolResult {
            id: (*id).into(),
            content: Vec::new(),
            is_error: false,
            error_kind: None,
        })
        .collect();
    Message::tool_results(results)
}

/// Journal `messages` for a fresh agent id as a run that stopped without finishing.
async fn crashed_run(journal: &MemoryJournal, messages: Vec<Message>) -> AgentId {
    use harness_core::Journal;
    let agent = AgentId::new();
    let mut events: Vec<Arc<Event>> = vec![Arc::new(Event::from(AgentSpawned {
        agent,
        lineage: Lineage::root(),
        policy: "p".into(),
        name: None,
        resumed: false,
        after: None,
        tool_use: None,
        lifetime: None,
    }))];
    events.extend(messages.into_iter().map(|m| {
        Arc::new(Event::from(MessageAppended {
            agent,
            message: Arc::new(m),
            usage: None,
            stop: None,
            counted: false,
        }))
    }));
    journal.append(&events).await.unwrap();
    agent
}

/// The `AgentFinished` events journaled for `agent`.
fn finishes(
    journal: &MemoryJournal,
    agent: AgentId,
) -> Vec<(Option<String>, Option<harness_core::CancelCause>)> {
    let events = journal.events_of(agent);
    let finished = events.iter().filter_map(|e| match e.as_ref() {
        Event::AgentFinished(f) => Some((f.error.clone(), f.cancel_cause)),
        _ => None,
    });
    finished.collect()
}

/// What `is_open` says of `agent`'s records as `load` and as `load_resume` return them.
async fn open_in(journal: &MemoryJournal, agent: AgentId) -> (bool, bool) {
    let all: Vec<Record> = journal.load(agent).try_collect().await.unwrap();
    let resume: Vec<Record> = journal.load_resume(agent).try_collect().await.unwrap();
    (is_open(all), is_open(resume))
}

#[tokio::test(flavor = "multi_thread")]
async fn abandon_closes_out_an_open_agent_without_running_it() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id = crashed_run(&journal, vec![Message::user("go"), tool_uses(&["a"])]).await;
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    assert_eq!(open_in(&journal, id).await, (true, true));

    harness.abandon(id).await.unwrap();
    assert_eq!(open_in(&journal, id).await, (false, false));
    let abandoned = Some("abandoned: finished without running after its process stopped".into());
    assert_eq!(finishes(&journal, id), [(abandoned.clone(), None)]);
    let seen = events.recv().await.unwrap();
    assert!(matches!(seen.as_ref(), Event::AgentFinished(f) if f.agent == id), "{seen:?}");
    let result = harness.abandon(id).await;
    assert!(matches!(result, Err(Error::AlreadyFinished(got)) if got == id), "{result:?}");

    // Resumed after it finished, then stopped again without finishing: open once more.
    journal
        .append(&[Arc::new(Event::from(AgentSpawned {
            agent: id,
            lineage: Lineage::root(),
            policy: "p".into(),
            name: None,
            resumed: true,
            after: None,
            tool_use: None,
            lifetime: None,
        }))])
        .await
        .unwrap();
    assert_eq!(open_in(&journal, id).await, (true, true));
    harness.abandon(id).await.unwrap();
    assert_eq!(finishes(&journal, id).len(), 2);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_with_a_record_that_needs_a_missing_feature_is_neither_resumed_nor_abandoned() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = || tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("done")])));
    let event = |id: AgentId, needs: &[&str]| {
        let event = json!({"event": "interrupted", "agent": id, "note": false, "needs": needs});
        Arc::new(serde_json::from_value::<Event>(event).unwrap())
    };

    let id = crashed_run(&journal, vec![Message::user("go")]).await;
    journal.append(&[event(id, &["later"])]).await.unwrap();
    let before = journal.records().len();
    let resumed = harness.resume(id, agent()).execute().await.map(drop);
    let records: Vec<_> = journal.load(id).try_collect().await.unwrap();
    let history = harness_core::history(records).map(drop);
    for refused in [resumed, harness.abandon(id).await, history] {
        let Err(Error::Journal(why)) = refused else { panic!("{refused:?}") };
        assert!(why.contains("later"), "{why}");
    }
    assert_eq!(journal.records().len(), before, "a refusal journals nothing");

    let id = crashed_run(&journal, vec![Message::user("go")]).await;
    let unneeded = json!({"event": "later", "agent": id});
    journal.append(&[Arc::new(serde_json::from_value(unneeded).unwrap())]).await.unwrap();
    let handle = harness.resume(id, agent()).execute().await.unwrap();
    assert_eq!(
        handle.join().await.unwrap().text(),
        "done",
        "an event that needs nothing is skipped"
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn abandon_closes_out_an_agent_that_stopped_after_a_checkpoint() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id = crashed_run(&journal, vec![Message::user("go")]).await;
    let checkpoint = harness_core::event::ContextCheckpoint {
        agent: id,
        version: harness_core::event::ContextCheckpoint::VERSION,
        lineage: Lineage::root(),
        messages: vec![Arc::new(Message::user("summary"))],
        turn: 0,
        last_stop: None,
        last_usage: None,
        interrupted: false,
    };
    journal.append(&[Arc::new(checkpoint.into())]).await.unwrap();
    // The resume read starts at the checkpoint, after the `AgentSpawned`.
    assert_eq!(open_in(&journal, id).await, (true, true));
    harness.abandon(id).await.unwrap();
    assert_eq!(finishes(&journal, id).len(), 1);
    assert_eq!(open_in(&journal, id).await, (false, false));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn abandon_fails_for_a_running_unknown_finished_or_shut_down_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let waiter = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(WaitForever));
    let running = harness.spawn(waiter).prompt("wait").execute().await.unwrap();
    let result = harness.abandon(running.id()).await;
    assert!(matches!(result, Err(Error::DuplicateAgent(got)) if got == running.id()), "{result:?}");
    assert!(finishes(&journal, running.id()).is_empty(), "the running agent is untouched");

    let unknown = AgentId::new();
    let result = harness.abandon(unknown).await;
    assert!(matches!(result, Err(Error::NotJournaled(got)) if got == unknown), "{result:?}");

    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("done")]));
    let finished = harness.spawn(tool_agent(provider)).prompt("go").execute().await.unwrap();
    finished.join().await.unwrap();
    let result = harness.abandon(finished.id()).await;
    assert!(matches!(result, Err(Error::AlreadyFinished(_))), "{result:?}");

    let open = crashed_run(&journal, vec![Message::user("go")]).await;
    harness.shutdown().await;
    let result = harness.abandon(open).await;
    assert!(matches!(result, Err(Error::ShutDown)), "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_instructions_are_checkpointed_after_the_repair_of_a_crashed_dispatch() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id = crashed_run(&journal, vec![Message::user("go")]).await;
    let reply = MessageAppended {
        agent: id,
        message: Arc::new(tool_uses(&["a"])),
        usage: Some(harness_core::Usage::default()),
        stop: Some(harness_core::StopReason::ToolUse),
        counted: false,
    };
    journal.append(&[Arc::new(reply.into())]).await.unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("after")]));
    let agent = tool_agent(provider.clone()).instructions("be brief");
    let handle = harness.resume(id, agent).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "after");
    let sent: Vec<harness_core::Role> =
        provider.requests()[0].messages.iter().map(|m| m.role).collect();
    use harness_core::Role::Assistant;
    use harness_core::Role::System;
    use harness_core::Role::Tool;
    use harness_core::Role::User;
    assert_eq!(sent, [System, User, Assistant, Tool]);

    let events = journal.events_of(id);
    let resumed =
        events.iter().position(|e| matches!(e.as_ref(), Event::AgentSpawned(s) if s.resumed));
    let kinds: Vec<&str> = events[resumed.unwrap()..].iter().map(|e| e.tag()).collect();
    assert_eq!(
        kinds,
        [
            "agent_spawned",
            "message_appended",
            "context_checkpoint",
            "message_appended",
            "model_call_completed",
            "agent_finished"
        ]
    );
    let checkpoint = events.iter().find_map(|e| match e.as_ref() {
        Event::ContextCheckpoint(c) => Some(c),
        _ => None,
    });
    let checkpoint = checkpoint.unwrap();
    assert_eq!(checkpoint.last_stop, None, "the checkpoint ends in the repair, not the reply");
    let records = journal.records().into_iter().filter(|r| r.event.agent() == Some(id));
    let rebuilt: Vec<harness_core::Role> =
        harness_core::history(records).unwrap().iter().map(|m| m.role).collect();
    assert_eq!(rebuilt, [System, User, Assistant, Tool, Assistant]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_answers_tool_uses_left_unanswered_by_a_crash() {
    for (answered_before_crash, interrupted) in
        [(None, vec!["a", "b"]), (Some(answered(&["a"])), vec!["b"])]
    {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let mut messages = vec![Message::user("go"), tool_uses(&["a", "b"])];
        messages.extend(answered_before_crash);
        let id = crashed_run(&journal, messages).await;

        let provider = Arc::new(ScriptedProvider::new(vec![Step::text("after")]));
        let handle = harness.resume(id, tool_agent(provider.clone())).execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "after");

        let first = &provider.requests()[0].messages;
        check_tool_pairing(first).unwrap();
        let repaired: Vec<(String, String, bool)> = first
            .last()
            .unwrap()
            .content
            .iter()
            .filter_map(Block::as_tool_result)
            .map(|r| (r.id.clone(), render_text(&r.content), r.is_error))
            .collect();
        let expected: Vec<(String, String, bool)> =
            interrupted.iter().map(|id| (id.to_string(), UNKNOWN_OUTCOME.into(), true)).collect();
        assert_eq!(repaired, expected);

        let journaled = labels(&journal.events_of(id));
        let resumed_at = journaled.iter().rposition(|l| l == "agent_spawned").unwrap();
        assert_eq!(
            journaled[resumed_at..],
            [
                "agent_spawned",
                "message_appended:tool",
                "message_appended:assistant",
                "model_call_completed",
                "agent_finished"
            ],
            "the repair is journaled under the resumed id"
        );

        let again = Arc::new(ScriptedProvider::new(vec![Step::text("again")]));
        harness
            .resume(id, tool_agent(again.clone()))
            .execute()
            .await
            .unwrap()
            .join()
            .await
            .unwrap();
        check_tool_pairing(&again.requests()[0].messages).unwrap();
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_fails_when_unanswered_tool_uses_are_not_at_the_end() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id =
        crashed_run(&journal, vec![Message::user("go"), tool_uses(&["a"]), Message::user("more")])
            .await;
    let result =
        harness.resume(id, tool_agent(Arc::new(ScriptedProvider::new(Vec::new())))).execute().await;
    assert!(matches!(result, Err(Error::Journal(_))), "got: {:?}", result.err());
    harness.shutdown().await;
}

/// A [`MemoryJournal`] whose `load` waits for [`GatedJournal::open`] once armed.
struct GatedJournal {
    inner: Arc<MemoryJournal>,
    armed: std::sync::atomic::AtomicBool,
    loading: tokio::sync::Notify,
    gate: Arc<tokio::sync::Semaphore>,
}

impl GatedJournal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MemoryJournal::new()),
            armed: false.into(),
            loading: tokio::sync::Notify::new(),
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
        })
    }

    fn open(&self) {
        self.gate.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
    }
}

#[async_trait]
impl Journal for GatedJournal {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.inner.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        let records = self.inner.load(agent);
        if !self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return records;
        }
        self.loading.notify_one();
        let gate = self.gate.clone();
        Box::pin(
            futures::stream::once(async move {
                let _ = gate.acquire().await;
                records
            })
            .flatten(),
        )
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_claims_the_id_before_reading_the_journal() {
    let journal = GatedJournal::new();
    let harness = Arc::new(Harness::builder(journal.clone()).build());
    let first = harness.spawn(tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("one")]))));
    let first = first.prompt("go").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    journal.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let resuming = tokio::spawn({
        let harness = harness.clone();
        async move {
            let agent = tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("two")])));
            harness.resume(id, agent).execute().await
        }
    });
    journal.loading.notified().await;

    let agent = tool_agent(Arc::new(ScriptedProvider::new(Vec::new())));
    let second = harness.resume(id, agent).execute();
    let second = tokio::time::timeout(Duration::from_secs(2), second)
        .await
        .expect("a second resume is refused without reading the journal");
    assert!(matches!(second, Err(Error::DuplicateAgent(got)) if got == id), "{:?}", second.err());

    journal.open();
    let resumed = resuming.await.unwrap().unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "two");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_continues_the_turn_counter() {
    /// Steps once and returns the turn counter.
    struct ReportTurn;
    #[async_trait]
    impl Policy for ReportTurn {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "ReportTurn".into()
        }

        async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
            let before = session.cx().turn();
            let request = session.build_request().await?;
            session.step(request, NonZeroUsize::new(16).unwrap()).await?;
            Ok(Arc::new(Message::assistant(format!("{before}->{}", session.cx().turn()))))
        }
    }

    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let steps = vec![Step::tool_use("c1", "echo", json!({"text": "hi"})), Step::text("one")];
    let first = harness.spawn(tool_agent(Arc::new(ScriptedProvider::new(steps))));
    let first = first.prompt("go").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let agent =
        Agent::new(Arc::new(ScriptedProvider::new(vec![Step::text("two")])), Arc::new(ReportTurn));
    let resumed = harness.resume(id, agent).execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "2->3", "resumed at turn 2");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spawning_after_shutdown_fails() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = harness_core::Cx::for_test(&harness);
    harness.shutdown().await;

    let agent = || tool_agent(Arc::new(ScriptedProvider::new(vec![Step::text("late")])));
    let result = harness.spawn(agent()).prompt("go").execute().await;
    assert!(matches!(result, Err(Error::ShutDown)), "{:?}", result.err());
    let result = cx.spawn(agent(), Lifetime::Agent).prompt("go").execute().await;
    assert!(matches!(result, Err(Error::ShutDown)), "{:?}", result.err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lagging_subscription_is_told_how_many_events_it_missed() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let log = Log::record(harness.subscribe(NonZeroUsize::MIN), Duration::from_millis(20));
    let handle = harness.spawn(tool_agent(Arc::new(ScriptedProvider::new(two_echo_calls()))));
    handle.prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;

    let seen = log.await.unwrap().seen;
    let lagged: Vec<_> = seen.iter().filter(|(_, l)| l == "lagged").collect();
    assert!(!lagged.is_empty(), "{seen:?}");
    assert!(lagged.iter().all(|(agent, _)| agent.is_none()));
    assert_eq!(seen.last().unwrap().1, "agent_finished", "the newest event survives");
}

/// Samples one reply, after making the journal fail if it holds one, and answers with it.
struct SampleOnce {
    fail_journal: Option<Arc<MemoryJournal>>,
}

#[async_trait]
impl Policy for SampleOnce {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SampleOnce".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        if let Some(journal) = &self.fail_journal {
            journal.fail_after(0);
        }
        Ok(session.sample(request).await?.message)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sampled_call_is_journaled() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let used = harness_core::Usage { input_tokens: 7, output_tokens: 3, ..Default::default() };
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("draft").usage(used)]));
    let agent = Agent::new(provider, Arc::new(SampleOnce { fail_journal: None }));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let id = handle.id();
    assert_eq!(handle.join().await.unwrap().text(), "draft");

    let events = journal.events_of(id);
    assert_eq!(
        labels(&events),
        ["agent_spawned", "message_appended:user", "model_call_completed", "agent_finished"]
    );
    let Event::ModelCallCompleted(completed) = events[2].as_ref() else { unreachable!() };
    assert_eq!((completed.call, completed.turn, completed.usage), (1, None, used));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sample_whose_completion_is_not_journaled_fails() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("draft")]));
    let policy = SampleOnce { fail_journal: Some(journal.clone()) };
    let agent = Agent::new(provider.clone(), Arc::new(policy));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let result = handle.join().await;
    assert!(matches!(result, Err(Error::Journal(_))), "got: {:?}", result.map(|m| m.text()));
    assert_eq!(provider.calls(), 1);
    assert_eq!(handle.usage().model_calls, 0, "a call that failed is not counted");
    harness.shutdown().await;
}

/// A [`MemoryJournal`] that keeps the labels of each `append` call's events.
struct Batches {
    inner: MemoryJournal,
    batches: std::sync::Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl Journal for Batches {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.batches.lock().unwrap().push(labels(events));
        self.inner.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_and_its_completion_are_one_append() {
    let journal = Arc::new(Batches { inner: MemoryJournal::new(), batches: Default::default() });
    let harness = Harness::builder(journal.clone()).build();
    let provider = Arc::new(ScriptedProvider::new(two_echo_calls()));
    harness.spawn(tool_agent(provider)).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;

    let batches = journal.batches.lock().unwrap().clone();
    let completions: Vec<&Vec<String>> =
        batches.iter().filter(|b| b.iter().any(|l| l == "model_call_completed")).collect();
    let reply = ["message_appended:assistant", "model_call_completed"];
    assert_eq!(completions, [&reply, &reply], "{batches:?}");
}

/// A tool's result, recorded by the tool before it returns.
#[derive(serde::Serialize, serde::Deserialize)]
struct Done {
    tool_use: String,
    result: String,
}

impl harness_core::event::CustomEvent for Done {
    const KIND: &'static str = "durability.done";
}

/// A tool named `recorded` whose unanswered calls recover the result it recorded, if any.
struct Recorded;

impl harness_core::Tool for Recorded {
    type Input = harness_core::Empty;
    type Output = String;

    fn name(&self) -> &str {
        "recorded"
    }
    fn description(&self) -> &str {
        "Record a result."
    }
    async fn call(
        &self,
        _input: harness_core::Empty,
        _cx: harness_core::Cx,
    ) -> Result<String, harness_core::ToolError> {
        Ok("ran".into())
    }
    async fn recover(
        &self,
        call: harness_core::UnansweredCall,
    ) -> Option<Result<String, harness_core::ToolError>> {
        let records: Vec<Record> = call.journal().load(call.agent()).try_collect().await.ok()?;
        let done = records.iter().filter_map(|r| r.custom::<Done>()?.ok());
        done.filter(|d| d.tool_use == call.tool_use().id).map(|d| Ok(d.result)).next()
    }
}

/// A tool named `boom` whose recovery panics.
struct Boom;

impl harness_core::Tool for Boom {
    type Input = harness_core::Empty;
    type Output = String;

    fn name(&self) -> &str {
        "boom"
    }
    fn description(&self) -> &str {
        "Panic on recovery."
    }
    async fn call(
        &self,
        _input: harness_core::Empty,
        _cx: harness_core::Cx,
    ) -> Result<String, harness_core::ToolError> {
        Ok("ran".into())
    }
    async fn recover(
        &self,
        _call: harness_core::UnansweredCall,
    ) -> Option<Result<String, harness_core::ToolError>> {
        panic!("boom")
    }
}

/// An assistant message calling each `(id, tool)`.
fn calls(uses: &[(&str, &str)]) -> Message {
    let content = uses
        .iter()
        .map(|(id, name)| {
            harness_core::Block::ToolUse(harness_core::ToolUse {
                id: (*id).into(),
                name: (*name).into(),
                input: json!({}),
            })
        })
        .collect();
    Message::new(harness_core::Role::Assistant, content)
}

/// A crashed run that called `recorded` as `a`, which recorded `from the journal`, and the
/// other `(id, tool)` calls, none of them answered.
async fn crashed_with_a_recorded_call(journal: &MemoryJournal, others: &[(&str, &str)]) -> AgentId {
    let uses: Vec<(&str, &str)> =
        [("a", "recorded")].into_iter().chain(others.iter().copied()).collect();
    let id = crashed_run(journal, vec![Message::user("go"), calls(&uses)]).await;
    let done = Done { tool_use: "a".into(), result: "from the journal".into() };
    let custom = harness_core::event::Custom {
        agent: id,
        kind: <Done as harness_core::event::CustomEvent>::KIND.into(),
        data: serde_json::to_value(done).unwrap(),
        durable: true,
    };
    journal.append(&[Arc::new(Event::from(custom))]).await.unwrap();
    id
}

fn recovering_agent(provider: Arc<ScriptedProvider>) -> Agent {
    Agent::new(provider, Arc::new(ToolLoop))
        .tool(Arc::new(Recorded))
        .tool(Arc::new(EchoTool))
        .tool(Arc::new(Boom))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_answers_unanswered_calls_with_what_their_tools_recover() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id = crashed_with_a_recorded_call(&journal, &[("b", "echo"), ("c", "boom")]).await;

    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("after")]));
    let handle = harness.resume(id, recovering_agent(provider.clone())).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "after");

    let first = &provider.requests()[0].messages;
    check_tool_pairing(first).unwrap();
    let repaired: Vec<(String, String, bool)> = first
        .last()
        .unwrap()
        .content
        .iter()
        .filter_map(Block::as_tool_result)
        .map(|r| (r.id.clone(), render_text(&r.content), r.is_error))
        .collect();
    assert_eq!(repaired[0], ("a".into(), "from the journal".into(), false));
    assert_eq!(repaired[1], ("b".into(), UNKNOWN_OUTCOME.into(), true), "a tool without recover");
    assert_eq!(repaired[2].0, "c");
    assert!(repaired[2].1.starts_with("tool panicked while recovering: boom"), "{}", repaired[2].1);
    assert!(repaired[2].2);
    harness.shutdown().await;
}

/// A tool named `delegate` that spawns a sub-agent and recovers the ids of those its call spawned.
struct Delegate;

impl harness_core::Tool for Delegate {
    type Input = harness_core::Empty;
    type Output = String;

    fn name(&self) -> &str {
        "delegate"
    }
    fn description(&self) -> &str {
        "Delegate to a sub-agent."
    }
    async fn call(
        &self,
        _input: harness_core::Empty,
        cx: harness_core::Cx,
    ) -> Result<String, harness_core::ToolError> {
        let provider = Arc::new(ScriptedProvider::new(vec![Step::text("delegated")]));
        let agent = Agent::new(provider, Arc::new(ToolLoop));
        Ok(cx.spawn(agent, Lifetime::Call).prompt("task").execute().await?.join().await?.text())
    }
    async fn recover(
        &self,
        call: harness_core::UnansweredCall,
    ) -> Option<Result<String, harness_core::ToolError>> {
        let spawned: Vec<AgentId> = call.sub_agents().try_collect().await.ok()?;
        Some(Ok(format!("spawned {spawned:?}")))
    }
}

/// A provider may use the id of an answered call again. The journal ends with the second call, as
/// if the process had stopped before its tool ran.
#[tokio::test]
async fn a_call_recovers_no_sub_agent_of_an_earlier_call_with_its_id() {
    let call = || common::calls("delegate", &["a"]);
    let whole = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(whole.clone()).build();
    let spawn = harness.spawn(delegating([call(), call(), Step::text("done")])).prompt("go");
    let handle = spawn.execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let calls_tool = |event: &Event| match event {
        Event::MessageAppended(m) => !m.message.tool_uses().is_empty(),
        _ => false,
    };
    let events: Vec<_> = whole.records().iter().map(|r| r.event.clone()).collect();
    let second = events.iter().rposition(|event| calls_tool(event)).unwrap();
    let journal = Arc::new(MemoryJournal::new());
    journal.append(&events[..=second]).await.unwrap();

    assert_eq!(resumed_results(journal, handle.id()).await, ["delegated", "spawned []"]);
}

/// The call ran in two runs of its agent, after a checkpoint and an answered call with its id. Of
/// both calls a sub-agent was resumed since.
#[tokio::test]
async fn a_call_recovers_its_sub_agents_of_every_run() {
    let journal = Arc::new(MemoryJournal::new());
    let result = ToolResult {
        id: "a".into(),
        content: text_content("ok"),
        is_error: false,
        error_kind: None,
    };
    let answered = vec![Message::user("go"), calls(&[("a", "delegate")])];
    let parent = crashed_run(&journal, answered).await;
    let spawned = |agent: AgentId, lineage: &Lineage, resumed| {
        Arc::new(Event::from(AgentSpawned {
            agent,
            lineage: lineage.clone(),
            policy: "p".into(),
            name: None,
            resumed,
            after: None,
            tool_use: (agent != parent).then(|| "a".into()),
            lifetime: None,
        }))
    };
    let appended = |message| {
        let message = Arc::new(message);
        Arc::new(Event::from(MessageAppended {
            agent: parent,
            message,
            usage: None,
            stop: None,
            counted: false,
        }))
    };
    let checkpoint = ContextCheckpoint {
        agent: parent,
        version: ContextCheckpoint::VERSION,
        lineage: Lineage::root(),
        messages: vec![Arc::new(Message::user("summary"))],
        turn: 1,
        last_stop: None,
        last_usage: None,
        interrupted: false,
    };
    let (earlier, first, second) = (AgentId::new(), AgentId::new(), AgentId::new());
    let (root, below) = (Lineage::root(), Lineage::root().child(parent));
    let events = [
        spawned(earlier, &below, false),
        appended(Message::tool_results(vec![result])),
        Arc::new(Event::from(checkpoint)),
        appended(calls(&[("a", "delegate")])),
        spawned(first, &below, false),
        spawned(earlier, &below, true),
        spawned(parent, &root, true),
        spawned(first, &below, true),
        spawned(second, &below, false),
    ];
    journal.append(&events).await.unwrap();
    let recovered = format!("spawned {:?}", [first, second]);
    assert_eq!(resumed_results(journal, parent).await, [recovered]);
}

fn delegating(steps: impl IntoIterator<Item = Step>) -> Agent {
    let provider = Arc::new(ScriptedProvider::new(steps));
    Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(Delegate))
}

/// Resume `id`, which calls `delegate`, and return the tool results in its history.
async fn resumed_results(journal: Arc<MemoryJournal>, id: AgentId) -> Vec<String> {
    let harness = Harness::builder(journal).build();
    let handle = harness.resume(id, delegating([Step::text("done")])).execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
    let history = handle.snapshot().history.clone();
    let results = history.iter().flat_map(|m| &m.content).filter_map(Block::as_tool_result);
    results.map(|result| render_text(&result.content)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_resume_journals_no_recovered_results() {
    let journal = Arc::new(MemoryJournal::new());
    let first = Harness::builder(journal.clone()).build();
    let second = Harness::builder(journal.clone()).build();
    let id = crashed_with_a_recorded_call(&journal, &[]).await;
    let recite = || {
        Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(Recite))
            .tool(Arc::new(Recorded))
    };

    let gate = Arc::new(Gate::default());
    let stale = recite().layer_spawn(gate.clone());
    let resume = tokio::spawn(async move {
        let result = second.resume(id, stale).execute().await;
        (second, result.map(|_| ()))
    });
    gate.arrived.notified().await;
    let fresh = first.resume(id, recite()).execute().await.unwrap();
    assert_eq!(fresh.join().await.unwrap().text(), "go||from the journal");
    gate.release.notify_one();
    let (second, result) = resume.await.unwrap();
    assert!(matches!(&result, Err(Error::StaleResume(a)) if *a == id), "got: {result:?}");

    let tool_messages =
        journal.events_of(id).iter().filter(|e| label(e) == "message_appended:tool").count();
    assert_eq!(tool_messages, 1, "only the fresh resume journaled its recovered result");
    first.shutdown().await;
    second.shutdown().await;
}
