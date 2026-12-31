//! Many appends at once.

use harness_core::AgentId;
use harness_core::Journal;
use harness_journal_postgres::PostgresJournal;

use crate::support::Db;
use crate::support::PATIENT;
use crate::support::events;
use crate::support::load;
use crate::support::note;
use crate::support::pool_of;
use crate::support::spawned;
use crate::support::within;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn many_agents_append_at_once_and_each_ones_sequences_rise() {
    let db = Db::new().await;
    let mut journals = Vec::new();
    for _ in 0..4 {
        journals.push(db.journal().await);
    }
    let appending = (0..64).map(|i| {
        let journal = journals[i % journals.len()].clone();
        tokio::spawn(async move {
            let agent = AgentId::new();
            journal.append(&[spawned(agent)]).await.unwrap();
            for number in 0..20 {
                journal.append(&[note(agent, number), note(agent, number)]).await.unwrap();
            }
            agent
        })
    });
    let appending: Vec<_> = appending.collect();
    for appending in appending {
        let agent = within("every append returns", appending).await.unwrap();
        let expected: Vec<_> = (0..20).flat_map(|number| [number, number]).collect();
        assert_eq!(events(&journals[0], agent).await[1..], expected);
        let seqs: Vec<u64> = load(&journals[0], agent).await.iter().map(|r| r.seq).collect();
        assert!(seqs.is_sorted_by(|a, b| a < b), "{seqs:?}");
    }
    // What a later reader in commit order relies on: an agent's transactions follow its sequences.
    let out_of_order: i64 = db
        .get(
            "SELECT count(*) FROM (SELECT xid, lag(xid) OVER (PARTITION BY agent ORDER BY seq)
                AS earlier FROM {s}.harness_records) AS records WHERE earlier > xid",
        )
        .await;
    assert_eq!(out_of_order, 0);
}

/// How many deadlocks the server has ended in this database.
async fn deadlocks(db: &Db) -> i64 {
    db.get("SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()").await
}

/// Appends for the same agents in different orders, each adding some of them and locking others.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn appends_for_the_same_agents_never_deadlock() {
    let db = Db::new().await;
    // Makes the appends of a round overlap.
    db.run(
        "CREATE FUNCTION {s}.dawdle() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
            PERFORM pg_sleep(0.002); RETURN NEW; END $$;
        CREATE TRIGGER dawdle BEFORE INSERT ON {s}.harness_agents
            FOR EACH ROW EXECUTE FUNCTION {s}.dawdle()",
    )
    .await;
    let before = deadlocks(&db).await;
    let pool = pool_of(db.options(), 8);
    for _ in 0..15 {
        let agents: Vec<AgentId> = (0..6).map(|_| AgentId::new()).collect();
        let appending = (0..8_usize).map(|i| {
            let mut agents = agents.clone();
            agents.rotate_left(i % 6);
            if i % 2 == 0 {
                agents.reverse();
            }
            agents.truncate(4);
            let (pool, schema) = (pool.clone(), &db.schema);
            async move {
                let journal = PostgresJournal::open(pool, schema, PATIENT).await.unwrap();
                let events: Vec<_> = agents.iter().map(|agent| note(*agent, i)).collect();
                journal.append(&events).await.unwrap();
            }
        });
        within("every append returns", futures::future::join_all(appending)).await;
    }
    let kept: i64 = db.get("SELECT count(*) FROM {s}.harness_records").await;
    assert_eq!(kept, 15 * 8 * 4);
    db.close(pool).await;
    assert_eq!(deadlocks(&db).await, before);
}
