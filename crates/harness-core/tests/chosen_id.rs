//! Spawning at a chosen id: the journal refuses a new agent at an id it already holds, and a resume
//! can start the one it lacks.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::*;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

/// Waits for one delivery or for its inbox to close, then answers "done".
struct WaitForClose;

#[async_trait]
impl Policy for WaitForClose {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "WaitForClose".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        match session.recv().await {
            Ok(_) | Err(Error::Closed) => Ok(Arc::new(Message::assistant("done"))),
            Err(e) => Err(e),
        }
    }
}

fn waiting() -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(WaitForClose))
}

fn chosen() -> AgentId {
    AgentId::from(uuid::Uuid::new_v4())
}

#[tokio::test]
async fn a_new_agent_at_a_journaled_id_is_refused_and_journals_nothing() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id = chosen();

    let reservation = harness.reserve_inbox_at(id).unwrap();
    assert_eq!(reservation.id(), id);
    let first = harness.spawn(waiting()).inbox(&reservation).execute().await.unwrap();
    assert_eq!(first.id(), id);
    assert!(matches!(&*journal.events_of(id)[0], Event::AgentSpawned(s) if !s.resumed));
    assert!(matches!(harness.reserve_inbox_at(id), Err(Error::DuplicateAgent(a)) if a == id));
    first.close_inbox();
    first.join().await.unwrap();

    let records = journal.records().len();
    let mut events = harness.subscribe(NonZeroUsize::new(16).unwrap());
    let reservation = harness.reserve_inbox_at(id).unwrap();
    let err = harness.spawn(waiting()).inbox(&reservation).prompt("again").execute().await.err();
    assert!(matches!(err, Some(Error::AlreadyJournaled(a)) if a == id), "got: {err:?}");
    assert_eq!(journal.records().len(), records, "nothing is appended, no AgentFinished");
    assert!(events.try_recv().unwrap().is_none(), "nothing is emitted");
    let err = harness.spawn(waiting()).inbox(&reservation).execute().await.err();
    assert!(matches!(err, Some(Error::InvalidSpawn(_))), "the refused spawn took the reservation");
    drop(reservation);

    let resumed = harness.resume(id, waiting()).execute().await.unwrap();
    resumed.close_inbox();
    resumed.join().await.unwrap();
    harness.shutdown().await;
    assert!(matches!(harness.reserve_inbox_at(chosen()), Err(Error::ShutDown)));
}

#[tokio::test]
async fn of_two_runtimes_spawning_at_one_id_exactly_one_succeeds() {
    let journal = Arc::new(MemoryJournal::new());
    let harnesses =
        [Harness::builder(journal.clone()).build(), Harness::builder(journal.clone()).build()];
    let id = chosen();
    let reservations = harnesses.each_ref().map(|h| h.reserve_inbox_at(id).unwrap());
    let (a, b) = tokio::join!(
        harnesses[0].spawn(waiting()).inbox(&reservations[0]).execute(),
        harnesses[1].spawn(waiting()).inbox(&reservations[1]).execute(),
    );
    let (won, lost) = match (a, b) {
        (Ok(handle), Err(e)) | (Err(e), Ok(handle)) => (handle, e),
        (a, b) => panic!("got: {:?}, {:?}", a.map(|h| h.id()), b.map(|h| h.id())),
    };
    assert!(matches!(lost, Error::AlreadyJournaled(a) if a == id), "got: {lost:?}");
    won.close_inbox();
    won.join().await.unwrap();
    let spawns =
        journal.events_of(id).iter().filter(|e| matches!(***e, Event::AgentSpawned(_))).count();
    assert_eq!(spawns, 1);
    for harness in harnesses {
        harness.shutdown().await;
    }
}

fn user(text: &str) -> Vec<Arc<Message>> {
    vec![Arc::new(Message::user(text))]
}

#[tokio::test]
async fn or_spawn_starts_an_agent_once_and_resumes_it_after() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id = chosen();
    let open = async |input: &str| {
        let agent = waiting().instructions("be brief");
        let resume = harness.resume(id, agent).prompt(input).or_spawn(user("first"));
        let handle = resume.execute().await.unwrap();
        handle.close_inbox();
        handle.join().await.unwrap();
        common::brief_history(&handle.snapshot().history)
    };
    let mut history = vec![r#"system "be brief""#, r#"user "first""#, r#"user "one""#];
    assert_eq!(open("one").await, history);
    history.push(r#"user "two""#);
    assert_eq!(open("two").await, history);

    let events = journal.events_of(id);
    let resumed: Vec<bool> = events
        .iter()
        .filter_map(|event| match &**event {
            Event::AgentSpawned(spawned) => Some(spawned.resumed),
            _ => None,
        })
        .collect();
    assert_eq!(resumed, [false, true]);
    harness.shutdown().await;
}

#[tokio::test]
async fn or_spawn_spawns_without_a_journal() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = harness.resume(chosen(), waiting()).or_spawn(user("first"));
    let agent = agent.execute().await.unwrap();
    assert_eq!(common::brief_history(&agent.snapshot().history), [r#"user "first""#]);
    harness.shutdown().await;
}

/// Holds a spawn until it is let on, by when its resume has read the journal.
struct Held(Arc<common::Gate>);

#[async_trait]
impl Middleware<Spawn> for Held {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        self.0.hold().await;
        next.run(req).await
    }
}

#[tokio::test]
async fn or_spawn_reports_an_agent_started_meanwhile_as_a_stale_resume() {
    let journal = Arc::new(MemoryJournal::new());
    let [late, early] = [(); 2].map(|()| Harness::builder(journal.clone()).build());
    let id = chosen();
    let gate = common::Gate::new();
    let held = waiting().layer_spawn(Arc::new(Held(gate.clone())));
    let lost = late.resume(id, held).or_spawn(user("late")).execute();
    let start = async {
        gate.reached().await;
        let started = early.resume(id, waiting()).or_spawn(user("early")).execute().await.unwrap();
        started.close_inbox();
        started.join().await.unwrap();
        gate.open();
    };
    let (lost, ()) = tokio::join!(lost, start);
    assert!(matches!(lost.err(), Some(Error::StaleResume(at)) if at == id));

    let again = late.resume(id, waiting()).or_spawn(user("late")).execute().await.unwrap();
    assert_eq!(common::brief_history(&again.snapshot().history), [r#"user "early""#]);
    for harness in [late, early] {
        harness.shutdown().await;
    }
}

/// Spawns a sub-agent at its id, answering what the sub-agent answers.
struct SpawnAt(AgentId);

#[async_trait]
impl Policy for SpawnAt {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SpawnAt".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        let reservation = cx.reserve_inbox_at(self.0)?;
        let provider = Arc::new(ScriptedProvider::new([Step::text("from the sub-agent")]));
        let agent = Agent::new(provider, Arc::new(Reply));
        let handle =
            cx.spawn(agent, Lifetime::Agent).inbox(&reservation).prompt("go").execute().await?;
        handle.join().await
    }
}

/// Calls the model once and answers its reply.
struct Reply;

#[async_trait]
impl Policy for Reply {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Reply".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let request = session.build_request().await?;
        Ok(session.call(request).await?.message)
    }
}

#[tokio::test]
async fn a_sub_agent_is_spawned_at_a_chosen_id() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let id = chosen();
    let lead = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(SpawnAt(id)));
    let handle = harness.spawn(lead).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "from the sub-agent");
    let Event::AgentSpawned(spawned) = &*journal.events_of(id)[0] else { panic!() };
    assert_eq!(spawned.lineage.parent(), Some(handle.id()));

    let lead = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(SpawnAt(id)));
    let again = harness.spawn(lead).execute().await.unwrap();
    let err = again.join().await.unwrap_err();
    assert!(matches!(err, Error::AlreadyJournaled(a) if a == id), "got: {err:?}");
    harness.shutdown().await;
}
