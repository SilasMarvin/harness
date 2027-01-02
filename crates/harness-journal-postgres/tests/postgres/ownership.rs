//! Which journal may append for an agent.

use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Session;
use harness_testing::ScriptedProvider;
use serde_json::Value;

use crate::failures::proxied;
use crate::support::Db;
use crate::support::Stop;
use crate::support::assert_taken;
use crate::support::events;
use crate::support::finished;
use crate::support::load;
use crate::support::newest;
use crate::support::note;
use crate::support::refusal;
use crate::support::resumed;
use crate::support::spawned;
use crate::support::within;

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_resume_takes_the_agent_from_the_journal_that_ran_it() {
    let db = Db::new().await;
    let (old, new) = (db.journal().await, db.journal().await);
    let (agent, other) = (AgentId::new(), AgentId::new());
    old.append(&[spawned(agent), note(agent, 1)]).await.unwrap();
    new.append(&[resumed(agent, newest(&new, agent).await)]).await.unwrap();

    assert_taken(old.append(&[note(agent, 2)]).await, agent);
    assert_taken(old.append(&[note(other, 2), note(agent, 2)]).await, agent);
    assert_taken(old.append(&[finished(agent)]).await, agent);
    assert_taken(old.append(&[note(agent, 3)]).await, agent);
    new.append(&[note(agent, 4)]).await.unwrap();
    let expected: [Value; 4] = ["agent_spawned".into(), 1.into(), "agent_spawned".into(), 4.into()];
    assert_eq!(events(&new, agent).await, expected);
    assert_eq!(events(&new, other).await, [0; 0], "a refused append keeps no agent's events");

    // Resuming takes it back.
    old.append(&[resumed(agent, newest(&old, agent).await)]).await.unwrap();
    old.append(&[note(agent, 5)]).await.unwrap();
    assert_taken(new.append(&[note(agent, 6)]).await, agent);
    let owned: (i64, i64) = (
        db.get("SELECT epoch FROM {s}.harness_agents").await,
        db.get("SELECT count(*) FROM {s}.harness_agents").await,
    );
    assert_eq!(owned, (3, 1), "each owner of the agent has an epoch");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_append_that_waits_for_the_takeover_is_refused() {
    let db = Db::new().await;
    let (old, new) = (db.journal().await, db.journal().await);
    let agent = AgentId::new();
    old.append(&[spawned(agent)]).await.unwrap();
    let read = newest(&new, agent).await;
    let gate = db.gate(Stop::BeforeCommit).await;
    let taking = tokio::spawn(async move { new.append(&[resumed(agent, read)]).await });
    db.waiting("advisory", 1).await;
    let late = tokio::spawn({
        let old = old.clone();
        async move { old.append(&[note(agent, 1)]).await }
    });
    db.waiting("transactionid", 1).await;
    gate.open().await;
    taking.await.unwrap().unwrap();
    assert_taken(late.await.unwrap(), agent);
    assert_eq!(events(&old, agent).await, ["agent_spawned", "agent_spawned"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn after_a_takeover_that_raced_appends_nothing_of_the_old_owner_follows() {
    let db = Db::new().await;
    for _ in 0..20 {
        let (old, new) = (db.journal().await, db.journal().await);
        let agent = AgentId::new();
        old.append(&[spawned(agent)]).await.unwrap();
        let running = tokio::spawn(async move {
            for number in 0.. {
                if let Err(e) = old.append(&[note(agent, number)]).await {
                    return (number, e);
                }
                // Leaves a resume the time to read the newest record and append after it.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            unreachable!()
        });
        // Each append makes the resume stale, so it may need several goes.
        let read = format!("SELECT last_seq FROM {{s}}.harness_agents WHERE agent = '{agent}'");
        while let Err(e) = new.append(&[resumed(agent, db.get::<i64>(&read).await as u64)]).await {
            assert!(matches!(e, Error::StaleResume(_)), "{e:?}");
        }
        let (appended, e) = within("the old owner is refused", running).await.unwrap();
        assert_taken(Err(e), agent);
        let mut expected = vec!["agent_spawned".into()];
        expected.extend((0..appended).map(Value::from));
        expected.push("agent_spawned".into());
        assert_eq!(events(&new, agent).await, expected);
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn finishing_an_agent_gives_it_up() {
    let db = Db::new().await;
    let (first, second) = (db.journal().await, db.journal().await);
    let agent = AgentId::new();
    first.append(&[spawned(agent), finished(agent)]).await.unwrap();
    second.append(&[resumed(agent, newest(&second, agent).await)]).await.unwrap();
    // As when the second's process died, and this one abandons the agent.
    first.append(&[finished(agent)]).await.unwrap();
    assert_taken(second.append(&[note(agent, 1)]).await, agent);
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_agent_finishes_once() {
    let db = Db::new().await;
    let (first, second) = (db.journal().await, db.journal().await);
    let agent = AgentId::new();
    first.append(&[spawned(agent), finished(agent)]).await.unwrap();
    for journal in [&first, &second] {
        let why = refusal(journal.append(&[finished(agent)]).await);
        assert!(why.contains("already finished"), "{why}");
    }
    assert_eq!(events(&first, agent).await, ["agent_spawned", "agent_finished"]);
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_agent_deleted_from_the_database_is_not_begun_again() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let agent = AgentId::new();
    journal.append(&[spawned(agent)]).await.unwrap();
    db.run("DELETE FROM {s}.harness_agents; DELETE FROM {s}.harness_records").await;
    let why = refusal(journal.append(&[note(agent, 1)]).await);
    assert!(why.contains("no longer in the database"), "{why}");
}

/// Takes what it is sent, until its inbox closes.
struct Listener;

#[async_trait::async_trait]
impl Policy for Listener {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Listener".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>, Error> {
        loop {
            match session.recv().await {
                Ok(_) => {}
                Err(Error::Closed) => return Ok(Arc::new(Message::assistant("done"))),
                Err(e) => return Err(e),
            }
        }
    }
}

fn listener() -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(Listener))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_agent_resumed_elsewhere_ends_unlike_one_whose_database_is_gone() {
    let db = Db::new().await;
    let running = Harness::builder(Arc::new(db.journal().await)).build();
    let other = Harness::builder(Arc::new(db.journal().await)).build();
    let handle = running.spawn(listener()).prompt("hi").execute().await.unwrap();
    let agent = handle.id();
    let taken = other.resume(agent, listener()).execute().await.unwrap();
    running.endpoint().close_inbox(agent).unwrap();
    let ended = within("the agent ends", handle.join()).await;
    assert!(matches!(ended, Err(Error::HeldElsewhere(held)) if held == agent), "{ended:?}");
    other.endpoint().close_inbox(agent).unwrap();
    assert_eq!(taken.join().await.unwrap().text(), "done", "the one that took it goes on");
    running.shutdown().await;
    other.shutdown().await;

    let (journal, proxy) = proxied(&db, Duration::from_secs(1)).await;
    let harness = Harness::builder(Arc::new(journal)).build();
    let handle = harness.spawn(listener()).prompt("hi").execute().await.unwrap();
    proxy.set_up(false);
    harness.endpoint().close_inbox(handle.id()).unwrap();
    let ended = within("the agent ends", handle.join()).await;
    assert!(matches!(ended, Err(Error::Journal(_))), "{ended:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn abandoning_from_another_process_ends_a_live_agent() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let running = Harness::builder(Arc::new(db.journal().await)).build();
    let other = Harness::builder(Arc::new(db.journal().await)).build();
    let handle = running.spawn(listener()).prompt("hi").execute().await.unwrap();
    let agent = handle.id();
    other.abandon(agent).await.unwrap();
    let kept = load(&journal, agent).await;
    assert!(!journal.last_run(agent).await.unwrap().unwrap().has_work_left());

    let main = running.endpoint();
    main.close_inbox(agent).unwrap();
    let ended = within("the agent ends", handle.join()).await;
    assert!(matches!(ended, Err(Error::HeldElsewhere(held)) if held == agent), "{ended:?}");
    assert_eq!(load(&journal, agent).await, kept, "the old process adds nothing");

    // The process that abandoned it, or any other, can resume it.
    let handle = running.resume(agent, listener()).prompt("again").execute().await.unwrap();
    main.close_inbox(agent).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    running.shutdown().await;
    other.shutdown().await;
}
