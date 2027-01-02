use std::sync::Arc;

use harness_core::Error;
use sqlx::AssertSqlSafe;
use sqlx::Connection;
use sqlx::PgPool;

use crate::error::Failure;
use crate::error::error;

/// The version of the tables this build reads and writes.
const VERSION: i32 = 2;

/// PostgreSQL cuts a longer name short.
const MAX_NAME: usize = 63;

/// Held while [`Schema::setup`] creates the tables, since `IF NOT EXISTS` fails when two
/// transactions create one thing at once.
const SETUP_LOCK: i64 = 0x6861_726e_6573_7331;

/// The PostgreSQL schema a journal keeps its tables in. Journals in different schemas share
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
    /// The name as an SQL identifier, in quotes.
    quoted: Arc<str>,
}

impl Schema {
    /// The schema called `name`, which is taken as it is, upper case and punctuation included.
    ///
    /// Fails with [`Error::Journal`] for a name PostgreSQL does not take: an empty one, one of more
    /// than 63 bytes, one with a NUL, or one that starts with `pg_`.
    pub fn new(name: &str) -> Result<Self, Error> {
        if name.is_empty() || name.len() > MAX_NAME {
            return Err(error(format!("a schema name has 1 to {MAX_NAME} bytes")));
        }
        if name.contains('\0') || name.starts_with("pg_") {
            return Err(error("a schema name has no NUL and does not start with `pg_`"));
        }
        Ok(Self { quoted: format!("\"{}\"", name.replace('"', "\"\"")).into() })
    }

    /// The SQL that [`setup`](Self::setup) runs, for a program that runs its own migrations: plain
    /// statements that change nothing when run again. Run it in one transaction, and not twice at
    /// once.
    pub fn sql(&self) -> String {
        let schema = &self.quoted;
        format!(
            r#"CREATE SCHEMA IF NOT EXISTS {schema};

CREATE TABLE IF NOT EXISTS {schema}.harness_journal (
    only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    version integer NOT NULL
);

-- One row per agent, locked by every append of the agent until it commits. first_seq and last_seq
-- are null only within the transaction that adds the row. Each append updates the row, and the
-- free space keeps its new version on the same page, as long as no index sees a change.
-- finished, work_left and detached tell of the agent's last run that it has ended, that a resume
-- would go on with its work, which is null of an agent that never ran, and that it was under the
-- runtime. They change only where a run starts or ends.
CREATE TABLE IF NOT EXISTS {schema}.harness_agents (
    agent uuid PRIMARY KEY,
    owner uuid NOT NULL,
    epoch bigint NOT NULL,
    first_seq bigint,
    last_seq bigint,
    finished boolean NOT NULL,
    work_left boolean,
    detached boolean NOT NULL
) WITH (fillfactor = 70);

CREATE INDEX IF NOT EXISTS harness_agents_first_seq ON {schema}.harness_agents (first_seq);

CREATE INDEX IF NOT EXISTS harness_agents_work_left ON {schema}.harness_agents (first_seq)
    WHERE work_left AND detached;

-- event is text because jsonb refuses an escaped NUL and rewrites numbers.
CREATE TABLE IF NOT EXISTS {schema}.harness_records (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    agent uuid NOT NULL,
    ts_millis bigint NOT NULL,
    xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
    checkpoint boolean NOT NULL,
    event text NOT NULL
);

CREATE INDEX IF NOT EXISTS harness_records_agent ON {schema}.harness_records (agent, seq);

CREATE INDEX IF NOT EXISTS harness_records_checkpoints ON {schema}.harness_records (agent, seq)
    WHERE checkpoint;

INSERT INTO {schema}.harness_journal (version) VALUES ({VERSION}) ON CONFLICT DO NOTHING;
"#
        )
    }

    /// Creates the schema and its tables where they do not exist. Changes nothing when they do, and
    /// may run in any number of processes at once. Needs the right to create them only when they
    /// are missing.
    ///
    /// Fails with [`Error::Journal`] when the schema holds the tables of an incompatible version,
    /// which it leaves as they are, and when the database's encoding is not UTF-8.
    pub async fn setup(&self, pool: &PgPool) -> Result<(), Error> {
        self.create(pool).await.map_err(|e| e.into_error("setting up the journal's tables"))
    }

    async fn create(&self, pool: &PgPool) -> Result<(), Failure> {
        let mut db = pool.acquire().await?;
        let mut tx = db.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(SETUP_LOCK).execute(&mut *tx).await?;
        if self.version(&mut tx).await?.is_none() {
            sqlx::raw_sql(AssertSqlSafe(self.sql())).execute(&mut *tx).await?;
        }
        self.check(&mut tx).await?;
        Ok(tx.commit().await?)
    }

    /// Fails unless this build can use the tables.
    pub(crate) async fn check(&self, db: &mut sqlx::PgConnection) -> Result<(), Failure> {
        let schema = &self.quoted;
        let version = self.version(db).await?;
        let encoding: String =
            sqlx::query_scalar("SELECT current_setting('server_encoding')").fetch_one(db).await?;
        let refused = match version {
            None => format!("schema {schema} has no journal; call Schema::setup first"),
            Some(version) if version != VERSION => format!(
                "schema {schema} holds a journal of version {version}, and this build needs \
                 version {VERSION}"
            ),
            Some(_) if encoding != "UTF8" => {
                format!("the database's encoding is {encoding}, and a journal needs UTF8")
            }
            Some(_) => return Ok(()),
        };
        Err(Failure::Refused(error(refused)))
    }

    /// The version of the tables, `None` where there are none.
    async fn version(&self, db: &mut sqlx::PgConnection) -> Result<Option<i32>, sqlx::Error> {
        let table = self.table("harness_journal");
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(&table)
            .fetch_one(&mut *db)
            .await?;
        if !exists {
            return Ok(None);
        }
        let version = AssertSqlSafe(format!("SELECT version FROM {table}"));
        sqlx::query_scalar(version).fetch_optional(db).await
    }

    /// `table` of this schema as SQL names it.
    pub(crate) fn table(&self, table: &str) -> String {
        format!("{}.{table}", self.quoted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_quoted_whole() {
        let schema = Schema::new(r#"My "own"; DROP"#).unwrap();
        assert_eq!(schema.table("t"), r#""My ""own""; DROP".t"#);
    }

    #[test]
    fn a_name_postgres_would_change_or_refuse_is_refused() {
        for name in ["", "pg_mine", "a\0b", &"é".repeat(32)] {
            assert!(matches!(Schema::new(name), Err(Error::Journal(_))), "{name:?}");
        }
        assert!(Schema::new(&"a".repeat(63)).is_ok());
    }
}
