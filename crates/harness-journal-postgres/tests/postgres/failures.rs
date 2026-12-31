//! Connections and servers that fail while an append runs.

use std::time::Duration;

use harness_core::AgentId;
use harness_core::Journal;
use harness_journal_postgres::PostgresJournal;
use serde_json::Value;

use crate::proxy::Cut;
use crate::proxy::Proxy;
use crate::support::Db;
use crate::support::PATIENT;
use crate::support::Stop;
use crate::support::events;
use crate::support::finished;
use crate::support::load;
use crate::support::newest;
use crate::support::note;
use crate::support::pool_of;
use crate::support::refusal;
use crate::support::resumed;
use crate::support::spawned;
use crate::support::within;

/// A journal behind a proxy, with one connection, so that one it lost and kept would stop it.
async fn proxied(db: &Db, timeout: Duration) -> (PostgresJournal, Proxy) {
    let proxy = Proxy::start(&db.options()).await;
    let pool = pool_of(proxy.options(db.options()), 1);
    (PostgresJournal::open(pool, &db.schema, timeout).await.unwrap(), proxy)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_connection_lost_around_the_commit_leaves_one_copy() {
    let db = Db::new().await;
    let (journal, proxy) = proxied(&db, PATIENT).await;
    let late = Cut::Late(Duration::from_millis(500));
    for cut in [Cut::Before, late, Cut::Reply] {
        let agent = AgentId::new();
        // The append that adds the agent, then one that finds it.
        for events in [[spawned(agent), note(agent, 1)], [note(agent, 2), note(agent, 3)]] {
            proxy.cut_next(cut);
            journal.append(&events).await.unwrap_or_else(|e| panic!("{cut:?}: {e}"));
            within("the commit is cut", proxy.has_cut()).await;
        }
        let expected: [Value; 4] = ["agent_spawned".into(), 1.into(), 2.into(), 3.into()];
        assert_eq!(events(&journal, agent).await, expected, "{cut:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_backend_terminated_before_or_in_its_commit_leaves_one_copy() {
    for stop in [Stop::BeforeCommit, Stop::InCommit] {
        let db = Db::new().await;
        let journal = db.journal().await;
        let agent = AgentId::new();
        let gate = db.gate(stop).await;
        let appending = tokio::spawn({
            let journal = journal.clone();
            async move { journal.append(&[spawned(agent), note(agent, 1)]).await }
        });
        let stopped = db.waiting("advisory", 1).await[0];
        db.terminate(stopped).await;
        // The next attempt has come as far.
        within("the append tries again", async {
            while db.waiting("advisory", 1).await.contains(&stopped) {}
        })
        .await;
        gate.open().await;
        appending.await.unwrap().unwrap();
        let expected: [Value; 2] = ["agent_spawned".into(), 1.into()];
        assert_eq!(events(&journal, agent).await, expected);
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_backend_terminated_between_appends_fails_none() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let agent = AgentId::new();
    for number in 0..3 {
        journal.append(&[note(agent, number)]).await.unwrap();
        let idle = "SELECT coalesce(min(pid), 0) FROM pg_stat_activity
            WHERE application_name = '{s}'";
        db.terminate(db.get(idle).await).await;
    }
    assert_eq!(events(&journal, agent).await, [0, 1, 2]);
}

/// The reply to the commit is lost, and another journal appends for the agent before this one can
/// ask what became of it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_commit_is_found_though_another_journal_appended_since() {
    let db = Db::new().await;
    let (journal, proxy) = proxied(&db, PATIENT).await;
    let other = db.journal().await;
    let agent = AgentId::new();
    other.append(&[note(agent, 0)]).await.unwrap();
    // As an abandon from a new process appends: this journal never took the agent.
    proxy.cut_next(Cut::Reply);
    let appending = tokio::spawn({
        let journal = journal.clone();
        async move { journal.append(&[note(agent, 1)]).await }
    });
    within("the commit is cut", proxy.has_cut()).await;
    proxy.set_up(false);
    within("the commit takes effect", async { while load(&other, agent).await.len() < 2 {} }).await;
    other.append(&[resumed(agent, newest(&other, agent).await)]).await.unwrap();
    proxy.set_up(true);
    appending.await.unwrap().unwrap();
    let expected: [Value; 3] = [0.into(), 1.into(), "agent_spawned".into()];
    assert_eq!(events(&other, agent).await, expected);
    let why = refusal(journal.append(&[note(agent, 2)]).await);
    assert!(why.contains("taken over"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_append_fails_at_its_deadline_and_works_once_the_database_is_back() {
    let db = Db::new().await;
    let timeout = Duration::from_secs(2);
    let (journal, proxy) = proxied(&db, timeout).await;
    let agent = AgentId::new();
    journal.append(&[spawned(agent)]).await.unwrap();
    proxy.set_up(false);
    let started = std::time::Instant::now();
    let why = refusal(journal.append(&[note(agent, 1)]).await);
    assert!(started.elapsed() >= timeout, "it tried until its deadline");
    assert!(why.contains("in 2s (last failure: ") && why.contains("nothing was appended"), "{why}");
    proxy.set_up(true);
    journal.append(&[note(agent, 2)]).await.unwrap();
    let expected: [Value; 2] = ["agent_spawned".into(), 2.into()];
    assert_eq!(events(&journal, agent).await, expected);

    // One that is still trying when the database comes back succeeds.
    proxy.set_up(false);
    let third = [note(agent, 3)];
    let (appended, ()) = futures::join!(journal.append(&third), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        proxy.set_up(true);
    });
    appended.unwrap();
    // So does a read.
    proxy.set_up(false);
    let (read, ()) = futures::join!(events(&journal, agent), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        proxy.set_up(true);
    });
    assert_eq!(read[1..], [2, 3]);
}

/// The commit takes effect, but its answer never comes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_append_whose_commit_is_not_answered_says_it_may_have_kept_its_events() {
    let db = Db::new().await;
    let (journal, proxy) = proxied(&db, Duration::from_secs(2)).await;
    let other = db.journal().await;
    let (kept, lost) = (AgentId::new(), AgentId::new());
    other.append(&[note(kept, 0), note(lost, 0)]).await.unwrap();
    for (agent, cut) in [(kept, Cut::Silence), (lost, Cut::Before)] {
        proxy.cut_next(cut);
        let appending = tokio::spawn({
            let journal = journal.clone();
            async move { journal.append(&[note(agent, 1)]).await }
        });
        within("the commit is cut", proxy.has_cut()).await;
        // So that no other attempt settles it.
        if cut == Cut::Before {
            proxy.set_up(false);
        }
        let why = refusal(appending.await.unwrap());
        assert!(why.contains("may have been appended"), "{cut:?}: {why}");
        proxy.set_up(true);
        let next = db.journal().await;
        within("another journal takes it", next.append(&[note(agent, 2)])).await.unwrap();
    }
    // This journal lost the agent it did take, and may still take the one it did not.
    let why = refusal(journal.append(&[finished(kept)]).await);
    assert!(why.contains("taken over"), "{why}");
    journal.append(&[finished(lost)]).await.unwrap();
    assert_eq!(events(&other, kept).await, [0, 1, 2]);
    let expected: [Value; 3] = [0.into(), 2.into(), "agent_finished".into()];
    assert_eq!(events(&other, lost).await, expected);
}

/// Neither of two appends learns what became of its commit: the first took effect and the second
/// did not.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_journal_remembers_an_agent_it_took_without_an_answer() {
    let db = Db::new().await;
    let (journal, proxy) = proxied(&db, Duration::from_secs(2)).await;
    let agent = AgentId::new();
    for (number, cut) in [(0, Cut::Silence), (1, Cut::Before)] {
        proxy.cut_next(cut);
        let appending = tokio::spawn({
            let journal = journal.clone();
            async move { journal.append(&[note(agent, number)]).await }
        });
        within("the commit is cut", proxy.has_cut()).await;
        proxy.set_up(cut == Cut::Silence);
        assert!(refusal(appending.await.unwrap()).contains("may have been appended"));
    }
    proxy.set_up(true);
    let other = db.journal().await;
    other.append(&[note(agent, 2)]).await.unwrap();
    let why = refusal(journal.append(&[note(agent, 3)]).await);
    assert!(why.contains("taken over"), "{why}");
    assert_eq!(events(&other, agent).await, [0, 2]);
}

/// The server does not learn that the connection of an append's transaction is gone.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_transaction_whose_client_is_gone_does_not_hold_its_agents_for_long() {
    let db = Db::new().await;
    let (journal, proxy) = proxied(&db, Duration::from_secs(4)).await;
    let agent = AgentId::new();
    proxy.cut_next(Cut::Late(Duration::from_secs(3600)));
    journal.append(&[note(agent, 1)]).await.unwrap();
    assert_eq!(events(&journal, agent).await, [1]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_dropped_append_still_runs_and_before_the_next_one() {
    let db = Db::new().await;
    let journal = db.journal().await;
    let agent = AgentId::new();
    for number in 0..20 {
        let events = [note(agent, number)];
        let mut appending = journal.append(&events);
        // Polled once, then dropped.
        assert!(futures::poll!(&mut appending).is_pending());
    }
    journal.append(&[note(agent, 20)]).await.unwrap();
    assert_eq!(events(&journal, agent).await, (0..=20).collect::<Vec<_>>());
}

/// What `synchronous_commit` is at each commit, for a role or server that sets it to each value.
#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_commit_is_flushed_whatever_the_default() {
    let db = Db::new().await;
    db.run(
        "CREATE TABLE {s}.commits (setting text);
        CREATE FUNCTION {s}.note_setting() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
            INSERT INTO {s}.commits VALUES (current_setting('synchronous_commit'));
            RETURN NULL; END $$;
        CREATE CONSTRAINT TRIGGER note_setting AFTER INSERT ON {s}.harness_records
            DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {s}.note_setting()",
    )
    .await;
    for (default, used) in [("off", "on"), ("local", "local"), ("remote_apply", "remote_apply")] {
        let options = db.options().options([("synchronous_commit", default)]);
        let journal = db.journal_with(options, PATIENT).await;
        journal.append(&[note(AgentId::new(), 1)]).await.unwrap();
        let setting: String = db.get("DELETE FROM {s}.commits RETURNING setting").await;
        assert_eq!(setting, used, "where the default is {default}");
    }
}

/// Defaults a role can have that would fail an attempt. An attempt that fails closes its
/// connection, so one that keeps it was the only one.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_attempt_does_not_depend_on_the_roles_settings() {
    let db = Db::new().await;
    let other = db.journal().await;
    let agent = AgentId::new();
    let strict = db.options().application_name(&format!("{}_strict", db.name)).options([
        ("default_transaction_isolation", "serializable"),
        ("statement_timeout", "200ms"),
        ("lock_timeout", "200ms"),
    ]);
    let pool = pool_of(strict, 1);
    let journal = PostgresJournal::open(pool.clone(), &db.schema, PATIENT).await.unwrap();
    other.append(&[note(agent, 0)]).await.unwrap();
    let connected = "SELECT pid FROM pg_stat_activity WHERE application_name = '{s}_strict'";
    let backend: i32 = db.get(connected).await;
    let gate = db.gate(Stop::BeforeCommit).await;
    let first = tokio::spawn(async move { other.append(&[note(agent, 1)]).await });
    db.waiting("advisory", 1).await;
    // Waits for the row, which then has changed since the transaction began.
    let second = tokio::spawn(async move { journal.append(&[note(agent, 2)]).await });
    assert_eq!(db.waiting("transactionid", 1).await, [backend]);
    tokio::time::sleep(Duration::from_millis(500)).await;
    gate.open().await;
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(db.get::<i32>(connected).await, backend, "one attempt was enough");
    assert_eq!(events(&db.journal().await, agent).await, [0, 1, 2]);
}

/// A failure that trying again cannot mend is returned at once, and quotes no event.
#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_lasting_failure_is_returned_at_once_without_the_event() {
    let db = Db::new().await;
    let journal = db.journal().await;
    db.run(
        "CREATE FUNCTION {s}.refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
            RAISE EXCEPTION 'refused %', NEW.event; END $$;
        CREATE TRIGGER refuse BEFORE INSERT ON {s}.harness_records
            FOR EACH ROW EXECUTE FUNCTION {s}.refuse()",
    )
    .await;
    let started = std::time::Instant::now();
    let why = refusal(journal.append(&[note(AgentId::new(), "a secret")]).await);
    assert!(started.elapsed() < PATIENT);
    assert!(why.contains("P0001") && why.contains("nothing was appended"), "{why}");
    assert!(!why.contains("secret"), "{why}");
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_failed_login_does_not_show_the_credentials() {
    let db = Db::new().await;
    let options = db.options().username("a_secret_role").password("a_secret_password");
    let opened = PostgresJournal::open(pool_of(options, 1), &db.schema, PATIENT).await;
    let why = refusal(opened.map(drop));
    assert!(why.contains("SQLSTATE 28"), "{why}");
    assert!(!why.contains("secret"), "{why}");
}
