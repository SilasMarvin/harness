//! What a caller may rely on after an operation failed: whether anything was journaled, and what
//! to do next.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::ToolLoop;
use common::brief;
use common::brief_history;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::ErrorKind;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::Record;
use harness_core::Result;
use harness_core::StopReason;
use harness_core::Usage;
use harness_core::event::AgentSpawned;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

/// Says how many messages its history holds.
fn counts() -> Agent {
    let counts = policy(|session| {
        let held = session.history().len();
        async move { Ok(Arc::new(Message::assistant(held.to_string()))) }.boxed()
    });
    Agent::new(provider([]), counts)
}

/// A harness whose append `faulty` fails, once its events are stored if `kept`.
fn failing(faulty: usize, kept: bool) -> (Harness, Arc<MemoryJournal>) {
    let memory = Arc::new(MemoryJournal::new());
    let journal = FaultyJournal::new(&memory, move |append, _| {
        let fault = if kept { Fault::FailOnceStored } else { Fault::Fail };
        (append == faulty).then_some(fault)
    });
    (Harness::builder(journal).build(), memory)
}

/// `SpawnBuilder::execute`, with the start kept, only the finish after it, or neither.
#[tokio::test]
async fn a_spawn_at_a_chosen_id_whose_write_failed_can_be_gone_on_with() {
    for (start, finish) in [(true, true), (false, true), (false, false)] {
        let journal = Arc::new(MemoryJournal::new());
        let faulty = FaultyJournal::new(&journal, move |append, _| match append {
            1 if start => Some(Fault::FailOnceStored),
            1 => Some(Fault::Fail),
            2 if !finish => Some(Fault::Fail),
            _ => None,
        });
        let harness = Harness::builder(faulty).build();
        let id = AgentId::new();
        let reservation = harness.reserve_inbox_at(id).unwrap();
        let spawn = harness.spawn(counts()).inbox(&reservation).prompt("go");
        let failed = spawn.execute().await.err();
        assert!(matches!(failed, Some(Error::Journal(_))), "{failed:?}");
        let journaled = brief(&journal.events_of(id));
        let kept: &[&str] = match (start, finish) {
            (true, _) => &["agent_spawned", r#"user "go""#, "finished"],
            (false, true) => &["finished"],
            (false, false) => &[],
        };
        assert_eq!(journaled, kept);

        let first = vec![Arc::new(Message::user("go"))];
        let agent = harness.resume(id, counts()).or_spawn(first).execute().await.unwrap();
        agent.join().await.unwrap();
        assert_eq!(brief_history(&agent.snapshot().history), [r#"user "go""#]);
        harness.shutdown().await;
    }
}

/// A journal whose reads fail while it is set to.
struct FailingReads(Arc<MemoryJournal>, AtomicBool);

#[async_trait]
impl Journal for FailingReads {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.0.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        if self.1.load(SeqCst) {
            let failed = Err(Error::Journal("the read failed".into()));
            return Box::pin(futures::stream::iter([failed]));
        }
        self.0.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.0.agents()
    }
}

/// `ResumeBuilder::execute` and `Harness::abandon`
#[tokio::test]
async fn a_failed_read_journals_nothing_and_leaves_the_agent_to_be_resumed_or_abandoned() {
    let memory = Arc::new(MemoryJournal::new());
    let journal = Arc::new(FailingReads(memory.clone(), AtomicBool::new(false)));
    let harness = Harness::builder(journal.clone()).build();
    let id = harness.spawn(counts()).prompt("go").execute().await.unwrap().id();
    while !harness.live_agents().is_empty() {
        tokio::task::yield_now().await;
    }
    let before = memory.records().len();
    journal.1.store(true, SeqCst);
    let failed = harness.resume(id, counts()).prompt("more").execute().await.err();
    assert!(matches!(failed, Some(Error::Journal(_))), "{failed:?}");
    let failed = harness.abandon(id).await;
    assert!(matches!(failed, Err(Error::Journal(_))), "{failed:?}");
    assert_eq!(memory.records().len(), before);
    journal.1.store(false, SeqCst);
    let resumed = harness.resume(id, counts()).prompt("more").execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "2");
    harness.shutdown().await;
}

/// `ResumeBuilder::execute`
#[tokio::test]
async fn a_resume_whose_write_failed_is_made_again_whether_the_write_was_kept_or_not() {
    for kept in [false, true] {
        // The first two are of the agent's first run.
        let (harness, journal) = failing(3, kept);
        let first = harness.spawn(counts()).prompt("go").execute().await.unwrap();
        first.join().await.unwrap();
        let resume = async || harness.resume(first.id(), counts()).prompt("more").execute().await;
        let failed = resume().await.err();
        assert!(matches!(failed, Some(Error::Journal(_))), "{failed:?}");
        let resumed = resume().await.unwrap();
        let held = if kept { "3" } else { "2" };
        assert_eq!(resumed.join().await.unwrap().text(), held, "kept: {kept}");
        let events = brief(&journal.events_of(first.id()));
        assert_eq!(events.iter().filter(|e| *e == "resumed").count(), 1 + usize::from(kept));
        harness.shutdown().await;
    }
}

/// `Harness::abandon`
#[tokio::test]
async fn an_abandon_whose_write_failed_says_when_made_again_whether_it_was_kept() {
    for kept in [false, true] {
        let (harness, journal) = failing(1, kept);
        let id = AgentId::new();
        let spawned = AgentSpawned {
            agent: id,
            lineage: Lineage::root(),
            policy: "p".into(),
            name: None,
            resumed: false,
            after: None,
            tool_use: None,
            lifetime: None,
        };
        journal.append(&[Arc::new(spawned.into())]).await.unwrap();
        let failed = harness.abandon(id).await;
        assert!(matches!(failed, Err(Error::Journal(_))), "{failed:?}");
        match harness.abandon(id).await {
            Err(Error::AlreadyFinished(at)) => assert!(kept && at == id),
            abandoned => assert!(!kept && abandoned.is_ok(), "{abandoned:?}"),
        }
        assert_eq!(brief(&journal.events_of(id)), ["agent_spawned", "finished"]);
        harness.shutdown().await;
    }
}

/// `Session::recv` and `Cx::wait_for_delivery`
#[tokio::test]
async fn an_agent_whose_write_failed_receives_nothing_more() {
    let (harness, _) = failing(2, false);
    let receives = policy(|session| {
        async move {
            let cx = session.cx().clone();
            cx.send(cx.agent_id(), text_content("news"))?;
            assert!(matches!(session.push(Message::user("lost")).await, Err(Error::Journal(_))));
            let received = session.recv().await;
            assert!(matches!(received, Err(Error::Journal(_))), "{received:?}");
            let waited = cx.wait_for_delivery().await;
            assert!(matches!(waited, Err(Error::Journal(_))), "{waited:?}");
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), receives)).execute().await.unwrap();
    let ended = handle.join().await;
    assert!(matches!(ended, Err(Error::Journal(_))), "{ended:?}");
    harness.shutdown().await;
}

/// An agent whose journal failed says so, and also what else it failed with, but not twice that the
/// journal did.
#[tokio::test]
async fn an_agent_that_failed_beside_its_journal_reports_both() {
    let own = || Error::Failed("the disk is on fire".into());
    // The failed write is a message's or the finish's.
    for (faulty, journals, both) in [(2, false, true), (2, true, false), (3, false, true)] {
        let (harness, _) = failing(faulty, false);
        let fails = policy(move |session| {
            async move {
                match session.push(Message::user("more")).await {
                    Err(error) if journals => Err(error),
                    _ => Err(own()),
                }
            }
            .boxed()
        });
        let handle = harness.spawn(Agent::new(provider([]), fails)).execute().await.unwrap();
        let Err(Error::Journal(why)) = handle.join().await else { panic!("it is a journal error") };
        assert!(why.contains("the append failed"), "{why}");
        assert_eq!(why.contains("the disk is on fire"), both, "{why}");
        assert_eq!(why.contains("the agent had failed"), both, "{why}");
        harness.shutdown().await;
    }
}

/// `Endpoint::request`
#[tokio::test]
async fn a_request_of_an_endpoint_to_nobody_fails_at_once() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let nobody = AgentId::new();
    let endpoint = harness.endpoint();
    let asked = endpoint.request(nobody, text_content("hello?"), Duration::MAX).now_or_never();
    let asked = asked.expect("it waits for nothing");
    assert!(matches!(asked, Err(Error::Unreachable(id)) if id == nobody), "{asked:?}");
    harness.shutdown().await;
}

/// `Session::checkpoint_context`
#[tokio::test]
async fn a_replacement_that_breaks_a_rule_is_refused_with_the_rule_it_breaks() {
    let (harness, journal) = failing(0, false);
    let replaces = policy(|session| {
        async move {
            let reply = Arc::new(Message::assistant("reply"));
            let outcome = Outcome::new(reply.clone(), StopReason::EndTurn, Usage::default());
            session.append_reply(outcome).await?;
            let user = || Arc::new(Message::user("summary"));
            for (what, replacement) in [
                ("it is empty", vec![]),
                ("it does not end in a reply", vec![reply.clone(), user()]),
                ("it has more replies than turns", vec![user(), reply.clone(), reply.clone()]),
            ] {
                let replaced = session.checkpoint_context(replacement).await;
                let Err(Error::Failed(why)) = replaced else { panic!("{what}: {replaced:?}") };
                assert!(why.contains("invalid context checkpoint"), "{why}");
                assert_eq!(
                    brief_history(session.history()),
                    [r#"user "go""#, r#"assistant "reply""#],
                    "{what}"
                );
            }
            Ok(reply)
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), replaces);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    let events = brief(&journal.events_of(handle.id()));
    assert_eq!(events, ["agent_spawned", r#"user "go""#, r#"assistant "reply""#, "finished"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_an_api_sent_with_an_error_reaches_the_caller_but_no_event() {
    const SENT: &str = "quoted from the prompt";
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let error = ProviderError::http(429, SENT).with_code("rate_limit_error");
    let provider = Arc::new(ScriptedProvider::new(vec![Step::provider_error(error)]));
    let agent = Agent::new(provider, Arc::new(ToolLoop));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let Err(Error::Provider(error)) = handle.join().await else { panic!() };
    assert_eq!(error.detail(), Some(SENT));
    harness.shutdown().await;

    let mut finish = None;
    while let Ok(event) = events.recv().await {
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains(SENT) && !format!("{event:?}").contains(SENT), "{json}");
        if let Event::AgentFinished(finished) = &*event {
            finish = Some((finished.error.clone().unwrap(), finished.error_kind.clone()));
        }
    }
    let (text, kind) = finish.unwrap();
    assert!(text.contains("http 429 (rate_limit_error)"), "{text}");
    assert_eq!(kind, Some(ErrorKind::Provider(ProviderErrorKind::RateLimited)));
    let records = serde_json::to_string(&journal.records()).unwrap();
    assert!(records.contains("rate_limit_error") && !records.contains(SENT), "{records}");
}

#[tokio::test]
async fn a_policy_fails_with_a_kind_of_its_own() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let down = || Error::Custom {
        kind: "my_app.queue_unavailable".into(),
        message: "the queue cannot be read".into(),
    };
    let fails = policy(move |_| async move { Err(down()) }.boxed());
    let handle = harness.spawn(Agent::new(provider([]), fails)).prompt("go").execute().await;
    let handle = handle.unwrap();
    let Err(error) = handle.join().await else { panic!() };
    assert!(matches!(&error, Error::Custom { kind, .. } if kind == "my_app.queue_unavailable"));
    harness.shutdown().await;

    let records = serde_json::to_string(&journal.records()).unwrap();
    let records: Vec<Record> = serde_json::from_str(&records).unwrap();
    let Event::AgentFinished(finished) = &*records.last().unwrap().event else { panic!() };
    assert_eq!(finished.error.as_deref(), Some("the queue cannot be read"));
    assert_eq!(finished.error_kind, Some(ErrorKind::Custom("my_app.queue_unavailable".into())));
}
