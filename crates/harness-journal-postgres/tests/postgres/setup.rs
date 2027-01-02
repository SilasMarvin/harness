//! Creating the tables, and refusing ones this build cannot use.

use harness_core::AgentId;
use harness_core::Journal;
use harness_journal_postgres::PostgresJournal;
use harness_journal_postgres::Schema;
use sqlx::AssertSqlSafe;

use crate::support::Db;
use crate::support::PATIENT;
use crate::support::events;
use crate::support::note;
use crate::support::options;
use crate::support::pool_of;
use crate::support::refusal;

async fn open(db: &Db) -> Result<(), harness_core::Error> {
    PostgresJournal::open(db.admin.clone(), &db.schema, PATIENT).await.map(drop)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn concurrent_setups_all_succeed() {
    for _ in 0..5 {
        let db = Db::empty();
        let setups = (0..8).map(|_| {
            let schema = db.schema.clone();
            tokio::spawn(async move { schema.setup(&pool_of(options(), 1)).await })
        });
        for setup in setups.collect::<Vec<_>>() {
            setup.await.unwrap().unwrap();
        }
        open(&db).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_second_setup_keeps_the_records_and_creates_nothing() {
    let db = Db::new().await;
    let agent = AgentId::new();
    db.journal().await.append(&[note(agent, 1)]).await.unwrap();
    // Such a connection may create nothing.
    let read_only = options().options([("default_transaction_read_only", "on")]);
    db.schema.setup(&pool_of(read_only, 1)).await.unwrap();
    assert_eq!(events(&db.journal().await, agent).await, [1]);
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_program_can_run_the_sql_itself_and_again() {
    let db = Db::empty();
    db.run(&db.schema.sql()).await;
    let agent = AgentId::new();
    db.journal().await.append(&[note(agent, 1)]).await.unwrap();
    db.run(&db.schema.sql()).await;
    db.schema.setup(&db.admin).await.unwrap();
    assert_eq!(events(&db.journal().await, agent).await, [1]);
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn an_incompatible_version_is_refused_and_left_alone() {
    let db = Db::new().await;
    db.run("UPDATE {s}.harness_journal SET version = 1").await;
    for result in [open(&db).await, db.schema.setup(&db.admin).await] {
        let why = refusal(result);
        assert!(why.contains("version 2") && why.contains("version 1"), "{why}");
    }
    assert_eq!(db.get::<i32>("SELECT version FROM {s}.harness_journal").await, 1);
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn opening_before_setup_says_so() {
    let db = Db::empty();
    let why = refusal(open(&db).await);
    assert!(why.contains("Schema::setup"), "{why}");
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_schema_name_is_taken_as_it_is() {
    let db = Db::empty();
    let name = format!(r#"Odd "é" \ '; {}"#, &db.name[db.name.len() - 12..]);
    let schema = Schema::new(&name).unwrap();
    schema.setup(&db.admin).await.unwrap();
    let journal = PostgresJournal::open(db.admin.clone(), &schema, PATIENT).await.unwrap();
    let agent = AgentId::new();
    journal.append(&[note(agent, 1)]).await.unwrap();
    assert_eq!(events(&journal, agent).await, [1]);
    let made: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_namespace WHERE nspname = $1")
        .bind(&name)
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(made, 1);
    let drop = format!("DROP SCHEMA \"{}\" CASCADE", name.replace('"', "\"\""));
    sqlx::raw_sql(AssertSqlSafe(drop)).execute(&db.admin).await.unwrap();
}

#[tokio::test]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn a_database_that_is_not_utf8_is_refused() {
    let db = Db::empty();
    let create = "CREATE DATABASE {s} ENCODING 'LATIN1' LOCALE 'C' TEMPLATE template0";
    db.run(create).await;
    let latin1 = pool_of(options().database(&db.name), 1);
    let refused = db.schema.setup(&latin1).await;
    latin1.close().await;
    db.run("DROP DATABASE {s} WITH (FORCE)").await;
    let why = refusal(refused);
    assert!(why.contains("LATIN1"), "{why}");
}
