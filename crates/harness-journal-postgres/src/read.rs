use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::LastRun;
use harness_core::Record;
use sqlx::AssertSqlSafe;
use sqlx::FromRow;
use sqlx::PgPool;
use sqlx::Postgres;
use sqlx::postgres::PgArguments;
use sqlx::postgres::PgRow;
use sqlx::query::QueryAs;
use tokio::time::Instant;
use uuid::Uuid;

use crate::Schema;
use crate::error::error;
use crate::retry::Expired;
use crate::retry::until;

/// How many records a query reads.
const RECORDS: usize = 64;
/// How many agents a query reads.
const AGENTS: usize = 1024;

/// Reads one schema, a page to a query.
#[derive(Clone)]
pub(crate) struct Reader {
    pool: PgPool,
    timeout: Duration,
    sql: Arc<Sql>,
}

struct Sql {
    span: Arc<str>,
    records: Arc<str>,
    back: Arc<str>,
    agents: Arc<str>,
    with_work_left: Arc<str>,
    last_run: Arc<str>,
}

/// Which of an agent's records to read.
#[derive(Clone, Copy)]
pub(crate) enum From {
    /// Those with this sequence or a later one.
    Seq(u64),
    /// Its newest checkpoint and those after it, or all when it has none.
    NewestCheckpoint,
}

impl Sql {
    fn new(schema: &Schema) -> Self {
        let (agents, records) = (schema.table("harness_agents"), schema.table("harness_records"));
        let page = |which: &str| {
            format!(
                "SELECT agent, first_seq FROM {agents} WHERE first_seq > $1{which}
                ORDER BY first_seq LIMIT $2"
            )
            .into()
        };
        Self {
            // The newest checkpoint and the newest record, as one committed state holds them.
            span: format!(
                "SELECT (SELECT seq FROM {records} WHERE agent = $1 AND checkpoint
                    ORDER BY seq DESC LIMIT 1), last_seq
                FROM {agents} WHERE agent = $1"
            )
            .into(),
            // With `agent = $1` the planner may walk the primary key past the records of every
            // other agent. Only the index on (agent, seq) has this order.
            records: format!(
                "SELECT seq, ts_millis, event FROM {records}
                WHERE (agent, seq) >= ($1, $2) AND (agent, seq) <= ($1, $3)
                ORDER BY agent, seq LIMIT $4"
            )
            .into(),
            back: format!(
                "SELECT seq, ts_millis, event FROM {records}
                WHERE (agent, seq) <= ($1, $2) AND agent >= $1
                ORDER BY agent DESC, seq DESC LIMIT $3"
            )
            .into(),
            agents: page(""),
            with_work_left: page(" AND work_left AND detached"),
            // Of a run that has ended, the newest record too, which is its end.
            last_run: format!(
                "SELECT finished, CASE WHEN finished THEN
                    (SELECT event FROM {records} WHERE seq = last_seq) END
                FROM {agents} WHERE agent = $1 AND work_left IS NOT NULL"
            )
            .into(),
        }
    }
}

impl Reader {
    pub(crate) fn new(pool: PgPool, schema: &Schema, timeout: Duration) -> Self {
        Self { pool, timeout, sql: Arc::new(Sql::new(schema)) }
    }

    /// The records of `agent` from `from` to its newest when the stream is first read.
    ///
    /// The records between two of an agent's sequences never change once the later one is
    /// committed: its appends take their sequences one after the other, and nothing removes any.
    /// So the pages hold one committed state although each is a query of its own.
    pub(crate) fn records(
        self,
        agent: AgentId,
        from: From,
    ) -> BoxStream<'static, Result<Record, Error>> {
        Box::pin(async_stream::try_stream! {
            let agent = Uuid::from(agent);
            let first = match from {
                // No record has a sequence past the column's largest.
                From::Seq(seq) => match i64::try_from(seq) {
                    Ok(seq) => Some(seq),
                    Err(_) => return,
                },
                From::NewestCheckpoint => None,
            };
            let span: Vec<(Option<i64>, i64)> =
                self.fetch(|| sqlx::query_as(AssertSqlSafe(self.sql.span.clone())).bind(agent)).await?;
            let Some((checkpoint, last)) = span.first().copied() else { return };
            let mut next = first.or(checkpoint).unwrap_or(0);
            while next <= last {
                let page: Vec<(i64, i64, String)> = self
                    .fetch(|| {
                        sqlx::query_as(AssertSqlSafe(self.sql.records.clone()))
                            .bind(agent)
                            .bind(next)
                            .bind(last)
                            .bind(RECORDS as i64)
                    })
                    .await?;
                let Some((end, ..)) = page.last() else { break };
                next = end + 1;
                for record in decode(page).await? {
                    yield record?;
                }
            }
        })
    }

    /// The records of `agent` below `before`, or all, newest first.
    ///
    /// The first page holds its newest when the stream is first read, so the pages after it hold
    /// one committed state with it, as those of [`records`](Self::records) do.
    pub(crate) fn back(
        self,
        agent: AgentId,
        before: Option<u64>,
    ) -> BoxStream<'static, Result<Record, Error>> {
        Box::pin(async_stream::try_stream! {
            let agent = Uuid::from(agent);
            // No record has a sequence past the column's largest.
            let before = before.and_then(|before| i64::try_from(before).ok());
            let mut last = before.map_or(i64::MAX, |before| before - 1);
            loop {
                let page: Vec<(i64, i64, String)> = self
                    .fetch(|| {
                        sqlx::query_as(AssertSqlSafe(self.sql.back.clone()))
                            .bind(agent)
                            .bind(last)
                            .bind(RECORDS as i64)
                    })
                    .await?;
                // Fewer than a page are the first ones.
                let next = page.get(RECORDS - 1).map(|(seq, ..)| seq - 1);
                for record in decode(page).await? {
                    yield record?;
                }
                let Some(next) = next else { break };
                last = next;
            }
        })
    }

    /// How the last run of `agent` stands.
    pub(crate) async fn last_run(&self, agent: AgentId) -> Result<Option<LastRun>, Error> {
        let row: Vec<(bool, Option<String>)> = self
            .fetch(|| {
                sqlx::query_as(AssertSqlSafe(self.sql.last_run.clone())).bind(Uuid::from(agent))
            })
            .await?;
        let end = match row.into_iter().next() {
            None => return Ok(None),
            Some((false, _)) => return Ok(Some(LastRun::Open)),
            Some((true, end)) => end,
        };
        let told = end.and_then(|end| LastRun::told_by(&Event::from_json(&end).ok()?));
        if told.is_some() {
            return Ok(told);
        }
        // Something was appended after the end, or it does not load, which reading it says.
        let mut back = self.clone().back(agent, None);
        while let Some(record) = back.try_next().await? {
            if let Some(run) = LastRun::told_by(&record.event) {
                return Ok(Some(run));
            }
        }
        Ok(None)
    }

    /// Every agent, in the order of its first record.
    pub(crate) fn agents(self) -> BoxStream<'static, Result<AgentId, Error>> {
        let sql = self.sql.agents.clone();
        self.list(sql)
    }

    /// Those with work left that ran under the runtime, in the same order.
    pub(crate) fn with_work_left(self) -> BoxStream<'static, Result<AgentId, Error>> {
        let sql = self.sql.with_work_left.clone();
        self.list(sql)
    }

    /// The agents that `sql` selects a page of.
    fn list(self, sql: Arc<str>) -> BoxStream<'static, Result<AgentId, Error>> {
        Box::pin(async_stream::try_stream! {
            let mut after = 0;
            loop {
                let page: Vec<(Uuid, i64)> = self
                    .fetch(|| {
                        sqlx::query_as(AssertSqlSafe(sql.clone()))
                            .bind(after)
                            .bind(AGENTS as i64)
                    })
                    .await?;
                let Some((_, end)) = page.last() else { break };
                after = *end;
                for (agent, _) in page {
                    yield AgentId::from(agent);
                }
            }
        })
    }

    /// The rows of `query`, trying again for up to `timeout`.
    async fn fetch<T>(
        &self,
        query: impl Fn() -> QueryAs<'static, Postgres, T, PgArguments> + Send + Sync,
    ) -> Result<Vec<T>, Error>
    where
        T: for<'r> FromRow<'r, PgRow> + Send + Unpin,
    {
        let deadline = Instant::now() + self.timeout;
        let rows = until(deadline, || async { Ok(query().fetch_all(&self.pool).await?) }).await;
        rows.map_err(|expired| match expired {
            Expired::Failed(failure) => failure.into_error("reading the journal failed"),
            Expired::Late(last) => {
                error(format!("reading the journal did not finish in {:?}{last}", self.timeout))
            }
        })
    }
}

/// The records `rows` hold. One that does not decode is an error naming it, in its place.
async fn decode(rows: Vec<(i64, i64, String)>) -> Result<Vec<Result<Record, Error>>, Error> {
    let decode = |(seq, ts_millis, event): (i64, i64, String)| match Event::from_json(&event) {
        Ok(event) => {
            Ok(Record { seq: seq as u64, ts_millis: ts_millis as u64, event: Arc::new(event) })
        }
        // The error's text can quote the event.
        Err(e) => Err(error(format!(
            "record {seq} does not load: {:?} error at column {} of its event",
            e.classify(),
            e.column()
        ))),
    };
    tokio::task::spawn_blocking(move || rows.into_iter().map(decode).collect())
        .await
        .map_err(|_| error("decoding records did not finish"))
}
