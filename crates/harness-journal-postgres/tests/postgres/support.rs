//! A database schema per test, and what tests append to it.
//!
//! `HARNESS_POSTGRES_URL` names the database, which `mise run postgres` sets. Its role must be able
//! to create schemas and databases.
use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Record;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::Custom;
use harness_journal_postgres::PostgresJournal;
use harness_journal_postgres::Schema;
use serde_json::Value;
use sqlx::AssertSqlSafe;
use sqlx::Connection;
use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::postgres::PgConnectOptions;
use sqlx::postgres::PgPoolOptions;

/// Long enough for any append a test expects to succeed.
pub const PATIENT: Duration = Duration::from_secs(30);

pub fn options() -> PgConnectOptions {
    let url = std::env::var("HARNESS_POSTGRES_URL").expect("HARNESS_POSTGRES_URL is set");
    url.parse().expect("HARNESS_POSTGRES_URL is a PostgreSQL URL")
}

pub fn pool_of(options: PgConnectOptions, connections: u32) -> PgPool {
    PgPoolOptions::new().max_connections(connections).connect_lazy_with(options)
}

/// A schema of its own, dropped with it.
pub struct Db {
    pub name: String,
    pub schema: Schema,
    /// For the test's own statements.
    pub admin: PgPool,
}

impl Db {
    pub fn empty() -> Self {
        let name = format!("harness_test_{}", AgentId::new().to_string().replace('-', ""));
        let schema = Schema::new(&name).unwrap();
        Self { name, schema, admin: pool_of(options(), 3) }
    }

    pub async fn new() -> Self {
        let db = Self::empty();
        db.schema.setup(&db.admin).await.unwrap();
        db
    }

    /// Options whose connections `pids` finds.
    pub fn options(&self) -> PgConnectOptions {
        options().application_name(&self.name)
    }

    /// A journal with a pool of its own, as one in another process has.
    pub async fn journal(&self) -> PostgresJournal {
        self.journal_with(self.options(), PATIENT).await
    }

    pub async fn journal_with(
        &self,
        options: PgConnectOptions,
        timeout: Duration,
    ) -> PostgresJournal {
        PostgresJournal::open(pool_of(options, 3), &self.schema, timeout).await.unwrap()
    }

    /// Runs `sql`, in which `{s}` is this schema.
    pub async fn run(&self, sql: &str) {
        let sql = sql.replace("{s}", &self.name);
        sqlx::raw_sql(AssertSqlSafe(sql)).execute(&self.admin).await.unwrap();
    }

    /// The one value `sql` selects, in which `{s}` is this schema.
    pub async fn get<T>(&self, sql: &str) -> T
    where
        T: for<'r> sqlx::Decode<'r, sqlx::Postgres>
            + sqlx::Type<sqlx::Postgres>
            + Send
            + Unpin
            + 'static,
    {
        let sql = sql.replace("{s}", &self.name);
        sqlx::query_scalar(AssertSqlSafe(sql)).fetch_one(&self.admin).await.unwrap()
    }

    /// Makes every append stop at `when`, holding what it holds by then, until the gate opens.
    pub async fn gate(&self, when: Stop) -> Gate {
        let key = AgentId::new()
            .to_string()
            .bytes()
            .fold(7_i64, |key, byte| key.wrapping_mul(31).wrapping_add(i64::from(byte)));
        let mut holder = PgConnection::connect_with(&options()).await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)").bind(key).execute(&mut holder).await.unwrap();
        self.run(&format!(
            "CREATE FUNCTION {{s}}.wait() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
                PERFORM pg_advisory_xact_lock_shared({key}); RETURN NULL; END $$;"
        ))
        .await;
        let timing = match when {
            Stop::BeforeCommit => "TRIGGER wait AFTER INSERT ON {s}.harness_records",
            Stop::InCommit => {
                "CONSTRAINT TRIGGER wait AFTER INSERT ON {s}.harness_records
                DEFERRABLE INITIALLY DEFERRED"
            }
        };
        self.run(&format!("CREATE {timing} FOR EACH ROW EXECUTE FUNCTION {{s}}.wait()")).await;
        Gate { holder }
    }

    /// Waits until `count` of the journals' connections wait for a lock of `kind`, and returns
    /// their backends.
    pub async fn waiting(&self, kind: &str, count: usize) -> Vec<i32> {
        let query = "SELECT pid FROM pg_stat_activity
            WHERE starts_with(application_name, $1) AND wait_event_type = 'Lock' AND wait_event = $2";
        within("the appends wait", async {
            loop {
                let pids: Vec<i32> = sqlx::query_scalar(query)
                    .bind(&self.name)
                    .bind(kind)
                    .fetch_all(&self.admin)
                    .await
                    .unwrap();
                if pids.len() >= count {
                    return pids;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
    }

    /// Closes `pool` and waits until the server has ended its connections, by when it has counted
    /// what they did.
    pub async fn close(&self, pool: PgPool) {
        pool.close().await;
        within("the connections end", async {
            let open = "SELECT count(*) FROM pg_stat_activity WHERE application_name = '{s}'";
            while self.get::<i64>(open).await > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    pub async fn terminate(&self, pid: i32) {
        let done: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
            .bind(pid)
            .fetch_one(&self.admin)
            .await
            .unwrap();
        assert!(done, "backend {pid} was there to terminate");
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", self.name);
        // A drop cannot await, and its runtime may be ending.
        let cleaned = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
            runtime.unwrap().block_on(async {
                let mut db = PgConnection::connect_with(&options()).await.unwrap();
                // What a failed test left behind may still hold its locks.
                let sql = format!("SET lock_timeout = '10s'; {sql}");
                sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut db).await
            })
        });
        if !matches!(cleaned.join(), Ok(Ok(_))) {
            eprintln!("schema {} was left in the database", self.name);
        }
    }
}

pub enum Stop {
    BeforeCommit,
    InCommit,
}

/// Holds appends back until it is opened.
pub struct Gate {
    holder: PgConnection,
}

impl Gate {
    pub async fn open(self) {
        self.holder.close().await.unwrap();
    }
}

/// `future`'s output, failing the test if it takes longer than any step of one should.
pub async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(60), future).await {
        Ok(output) => output,
        Err(_) => panic!("{what}: not within a minute"),
    }
}

pub fn spawned(agent: AgentId) -> Arc<Event> {
    spawn_event(agent, false, None)
}

pub fn resumed(agent: AgentId, after: u64) -> Arc<Event> {
    spawn_event(agent, true, Some(after))
}

fn spawn_event(agent: AgentId, resumed: bool, after: Option<u64>) -> Arc<Event> {
    Arc::new(Event::from(AgentSpawned {
        agent,
        lineage: Lineage::root(),
        policy: "test".into(),
        name: None,
        resumed,
        after,
        tool_use: None,
        lifetime: None,
    }))
}

pub fn finished(agent: AgentId) -> Arc<Event> {
    Arc::new(Event::from(AgentFinished {
        agent,
        message: None,
        error: None,
        error_kind: None,
        cancel_cause: None,
    }))
}

pub fn note(agent: AgentId, data: impl Into<Value>) -> Arc<Event> {
    let (kind, data) = ("note".into(), data.into());
    Arc::new(Event::from(Custom { agent, kind, data, durable: true }))
}

pub async fn load(journal: &dyn Journal, agent: AgentId) -> Vec<Record> {
    journal.load(agent).try_collect().await.unwrap()
}

pub async fn newest(journal: &dyn Journal, agent: AgentId) -> u64 {
    load(journal, agent).await.last().expect("the agent has records").seq
}

/// The events of `agent`: a note's data, or another event's tag.
pub async fn events(journal: &dyn Journal, agent: AgentId) -> Vec<Value> {
    let event = |record: &Record| match &*record.event {
        Event::Custom(note) => note.data.clone(),
        event => event.tag().into(),
    };
    load(journal, agent).await.iter().map(event).collect()
}

/// Panics unless `result` says that `agent` is another journal's.
#[track_caller]
pub fn assert_taken(result: Result<(), Error>, agent: AgentId) {
    assert!(matches!(result, Err(Error::HeldElsewhere(held)) if held == agent), "{result:?}");
}

/// The text of the [`Error::Journal`] that `result` must be.
pub fn refusal(result: Result<(), Error>) -> String {
    match result {
        Err(Error::Journal(why)) => why,
        other => panic!("expected Error::Journal, got {other:?}"),
    }
}
