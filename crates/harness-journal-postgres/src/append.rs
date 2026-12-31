use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::now_millis;
use parking_lot::Mutex;
use sqlx::AssertSqlSafe;
use sqlx::Connection;
use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::Postgres;
use sqlx::pool::PoolConnection;
use tokio::time::Instant;
use uuid::Uuid;

use crate::Schema;
use crate::error::Failure;
use crate::error::error;
use crate::retry::Expired;
use crate::retry::until;
use crate::turns::Turns;

/// Appends to one schema as one owner.
pub(crate) struct Writer {
    pool: PgPool,
    timeout: Duration,
    owner: Uuid,
    /// What this owner knows of the agents it has taken. An agent leaves it when this owner
    /// journals its `AgentFinished`.
    taken: Mutex<HashMap<AgentId, Taken>>,
    pub(crate) turns: Arc<Turns>,
    sql: Sql,
}

/// How an owner knows that it took an agent.
#[derive(Clone)]
enum Taken {
    Committed,
    /// By a transaction whose commit got no answer.
    Unanswered(Written),
}

/// Records a transaction wrote, told from any other transaction's by one of them.
#[derive(Clone)]
struct Written {
    seq: i64,
    xid: String,
}

/// The events of one append, checked as far as they can be without the database.
pub(crate) struct Batch {
    agents: BTreeMap<AgentId, Part>,
    // One entry per event in each.
    event_agents: Vec<Uuid>,
    checkpoints: Vec<bool>,
    events: Vec<String>,
}

/// What a batch does to one agent.
#[derive(Default)]
struct Part {
    /// What its first event says the journal must hold of it.
    needs: Needs,
    spawns: bool,
    /// Its first event is an `AgentFinished`.
    finishes_first: bool,
    /// Its last event is an `AgentFinished`.
    finished: bool,
}

#[derive(Default)]
enum Needs {
    #[default]
    Anything,
    NoRecords,
    /// This sequence, as that of its newest record.
    Newest(u64),
}

/// A locked row of `harness_agents`.
struct Row {
    agent: Uuid,
    owner: Uuid,
    append_id: Uuid,
    /// `None` for a row this transaction added.
    last_seq: Option<i64>,
    finished: bool,
}

struct Sql {
    add_agents: Arc<str>,
    lock_agents: Arc<str>,
    write: Arc<str>,
    find: Arc<str>,
}

/// The UUID of `agent`, which its string is.
pub(crate) fn uuid(agent: AgentId) -> Uuid {
    agent.to_string().parse().expect("an agent id is a UUID")
}

impl Batch {
    pub(crate) fn of(events: &[Arc<Event>]) -> Result<Self, Error> {
        let mut batch = Self {
            agents: BTreeMap::new(),
            event_agents: Vec::with_capacity(events.len()),
            checkpoints: Vec::with_capacity(events.len()),
            events: Vec::with_capacity(events.len()),
        };
        for event in events {
            let tag = event.tag();
            let Some(agent) = event.agent() else {
                return Err(error(format!("`{tag}` cannot be journaled: it belongs to no agent")));
            };
            if !event.is_durable() {
                return Err(error(format!("`{tag}` cannot be journaled: it is not durable")));
            }
            let first = !batch.agents.contains_key(&agent);
            let part = batch.agents.entry(agent).or_default();
            part.finished = matches!(**event, Event::AgentFinished(_));
            part.finishes_first |= first && part.finished;
            if let Event::AgentSpawned(spawned) = &**event {
                part.spawns = true;
                part.needs = match (spawned.resumed, spawned.after) {
                    (false, _) if !first => return Err(Error::AlreadyJournaled(agent)),
                    (_, Some(_)) if !first => return Err(Error::StaleResume(agent)),
                    (false, _) => Needs::NoRecords,
                    (true, Some(after)) => Needs::Newest(after),
                    (true, None) => Needs::Anything,
                };
            }
            // Its error can quote the event.
            let json = event.to_json().map_err(|_| {
                error(format!("`{tag}` cannot be journaled: Event::to_json refuses it"))
            })?;
            batch.event_agents.push(uuid(agent));
            batch.checkpoints.push(matches!(**event, Event::ContextCheckpoint(_)));
            batch.events.push(json);
        }
        Ok(batch)
    }

    pub(crate) fn agents(&self) -> Vec<AgentId> {
        self.agents.keys().copied().collect()
    }

    fn part(&self, agent: Uuid) -> &Part {
        &self.agents[&AgentId::from(agent)]
    }

    /// The agents whose part of this batch passes `filter`.
    fn agents_where(&self, filter: impl Fn(&Part) -> bool) -> Vec<Uuid> {
        self.agents.iter().filter(|(_, part)| filter(part)).map(|(id, _)| uuid(*id)).collect()
    }
}

impl Writer {
    pub(crate) fn new(pool: PgPool, schema: &Schema, timeout: Duration) -> Self {
        let (agents, records) = (schema.table("harness_agents"), schema.table("harness_records"));
        let sql = Sql {
            add_agents: format!(
                "INSERT INTO {agents} (agent, owner, epoch, append_id, finished)
                SELECT agent, $2, 0, $3, false FROM unnest($1::uuid[]) AS added (agent)
                ORDER BY agent
                ON CONFLICT (agent) DO NOTHING"
            )
            .into(),
            lock_agents: format!(
                "SELECT agent, owner, append_id, last_seq, finished FROM {agents}
                WHERE agent = ANY($1) ORDER BY agent FOR UPDATE"
            )
            .into(),
            write: format!(
                "WITH written AS (
                    INSERT INTO {records} (agent, ts_millis, checkpoint, event)
                    SELECT agent, $4, checkpoint, event
                    FROM unnest($1::uuid[], $2::boolean[], $3::text[])
                        WITH ORDINALITY AS events (agent, checkpoint, event, n)
                    ORDER BY n
                    RETURNING agent, seq
                ), ends AS (
                    SELECT agent, min(seq) AS first_seq, max(seq) AS last_seq
                    FROM written GROUP BY agent
                )
                UPDATE {agents} AS agents SET
                    owner = $5,
                    epoch = agents.epoch + CASE WHEN agents.agent = ANY($7) THEN 1 ELSE 0 END,
                    append_id = $6,
                    first_seq = coalesce(agents.first_seq, ends.first_seq),
                    last_seq = ends.last_seq,
                    finished = agents.agent = ANY($8)
                FROM ends WHERE agents.agent = ends.agent
                RETURNING ends.last_seq, pg_current_xact_id()::text"
            )
            .into(),
            find: format!(
                "SELECT EXISTS (SELECT FROM {records} WHERE seq = $1 AND xid = $2::text::xid8)"
            )
            .into(),
        };
        Self {
            pool,
            timeout,
            owner: Uuid::new_v4(),
            taken: Mutex::default(),
            turns: Arc::default(),
            sql,
        }
    }

    /// Appends `batch`, trying again until `deadline`. No other append of its agents may run in
    /// this writer meanwhile.
    pub(crate) async fn append(&self, batch: Batch, deadline: Instant) -> Result<(), Error> {
        let id = Uuid::new_v4();
        let unanswered = Mutex::new(None);
        let appended = until(deadline, || self.attempt(&batch, id, deadline, &unanswered)).await;
        let unanswered = unanswered.into_inner();
        self.remember(&batch, appended.is_ok(), unanswered.as_ref());
        let why = match appended {
            Ok(()) => return Ok(()),
            Err(Expired::Failed(Failure::Refused(e))) => return Err(e),
            Err(Expired::Failed(failure)) => failure.into_error("an append failed").to_string(),
            Err(Expired::Late(last)) => {
                format!("an append did not finish in {:?}{last}", self.timeout)
            }
        };
        let kept = match unanswered {
            None => "nothing was appended",
            Some(_) => "its commit got no answer, so its events may have been appended",
        };
        Err(error(format!("{why}; {kept}")))
    }

    /// Note what this owner now knows of the agents of `batch`.
    fn remember(&self, batch: &Batch, committed: bool, unanswered: Option<&Written>) {
        let mut taken = self.taken.lock();
        for (agent, part) in &batch.agents {
            match unanswered {
                _ if committed && part.finished => {
                    taken.remove(agent);
                }
                _ if committed => {
                    taken.insert(*agent, Taken::Committed);
                }
                Some(written) if !matches!(taken.get(agent), Some(Taken::Committed)) => {
                    taken.insert(*agent, Taken::Unanswered(written.clone()));
                }
                _ => {}
            }
        }
    }

    /// Appends `batch` in one transaction, unless an earlier attempt already did. While
    /// `unanswered` is set, the transaction that wrote it may have committed.
    async fn attempt(
        &self,
        batch: &Batch,
        id: Uuid,
        deadline: Instant,
        unanswered: &Mutex<Option<Written>>,
    ) -> Result<(), Failure> {
        let mut checkout = Checkout { db: self.pool.acquire().await?, settled: false };
        let mut tx = checkout.db.begin_with(AssertSqlSafe(self.begin(deadline))).await?;
        let rows = self.lock(&mut tx, batch, id).await?;
        // With the rows locked, every transaction that wrote to these agents has ended.
        let written = unanswered.lock().clone();
        if let Some(written) = written {
            let last = |row: &Row| row.append_id == id && row.last_seq.is_some();
            // Another owner may have appended since.
            let committed = rows.iter().any(last) || self.find(&mut tx, &written).await?;
            *unanswered.lock() = None;
            if committed {
                return Ok(());
            }
        }
        let taking = match self.check(&mut tx, batch, &rows).await {
            Ok(taking) => taking,
            Err(refused) => {
                tx.rollback().await?;
                checkout.settled = true;
                return Err(refused);
            }
        };
        let written = self.write(&mut tx, batch, id, &taking).await?;
        *unanswered.lock() = Some(written);
        tx.commit().await?;
        *unanswered.lock() = None;
        checkout.settled = true;
        Ok(())
    }

    /// Begins a transaction whose commit is durable and which `deadline` ends on the server too,
    /// whatever the server's settings.
    fn begin(&self, deadline: Instant) -> String {
        let millis = |wait: Duration| wait.as_millis().clamp(1, i32::MAX as u128);
        let lock = millis(deadline.saturating_duration_since(Instant::now()));
        // Shorter than `timeout`, so that an attempt whose connection was lost unknown to the
        // server does not keep the next one from the rows until the deadline.
        let idle = millis(self.timeout / 2);
        format!(
            "BEGIN ISOLATION LEVEL READ COMMITTED;
            SELECT set_config('synchronous_commit', 'on', true)
                WHERE current_setting('synchronous_commit') = 'off';
            SET LOCAL statement_timeout = 0;
            SET LOCAL lock_timeout = {lock};
            SET LOCAL idle_in_transaction_session_timeout = {idle}"
        )
    }

    /// Locks the rows of the agents of `batch`, adding those that are missing.
    ///
    /// Adding waits only for a transaction that is adding the same agent, and locking only for one
    /// that holds a row this one saw committed. Both go in the order of the ids, so no two appends
    /// wait for each other.
    async fn lock(
        &self,
        db: &mut PgConnection,
        batch: &Batch,
        id: Uuid,
    ) -> Result<Vec<Row>, sqlx::Error> {
        let known = {
            let taken = self.taken.lock();
            batch.agents.keys().all(|agent| matches!(taken.get(agent), Some(Taken::Committed)))
        };
        let agents = batch.agents_where(|_| true);
        if !known {
            sqlx::query(AssertSqlSafe(self.sql.add_agents.clone()))
                .bind(&agents)
                .bind(self.owner)
                .bind(id)
                .execute(&mut *db)
                .await?;
        }
        let rows: Vec<(Uuid, Uuid, Uuid, Option<i64>, bool)> =
            sqlx::query_as(AssertSqlSafe(self.sql.lock_agents.clone()))
                .bind(&agents)
                .fetch_all(db)
                .await?;
        let row = |(agent, owner, append_id, last_seq, finished)| Row {
            agent,
            owner,
            append_id,
            last_seq,
            finished,
        };
        Ok(rows.into_iter().map(row).collect())
    }

    /// The agents this owner takes by appending `batch`. Fails if the journal refuses it.
    async fn check(
        &self,
        db: &mut PgConnection,
        batch: &Batch,
        rows: &[Row],
    ) -> Result<Vec<Uuid>, Failure> {
        let refuse = |why: String| Err(Failure::Refused(error(why)));
        if rows.len() != batch.agents.len() {
            return refuse("an agent this journal runs is no longer in the database".into());
        }
        let mut taking = Vec::new();
        for row in rows {
            let (agent, part) = (AgentId::from(row.agent), batch.part(row.agent));
            let newest = row.last_seq.map(|seq| seq as u64);
            match part.needs {
                Needs::NoRecords if newest.is_some() => {
                    return Err(Failure::Refused(Error::AlreadyJournaled(agent)));
                }
                Needs::Newest(after) if newest != Some(after) => {
                    return Err(Failure::Refused(Error::StaleResume(agent)));
                }
                _ => {}
            }
            if row.owner == self.owner {
                if let Some(taken) = self.taken.lock().get_mut(&agent) {
                    *taken = Taken::Committed;
                }
            } else if !part.spawns && self.took(db, agent).await? {
                return refuse(format!("agent {agent} has been taken over by another journal"));
            }
            if part.finishes_first && row.finished {
                return refuse(format!("agent {agent} has already finished"));
            }
            if part.spawns || newest.is_none() || row.owner != self.owner {
                taking.push(row.agent);
            }
        }
        Ok(taking)
    }

    /// Whether this owner ever took `agent`, whose row is locked.
    async fn took(&self, db: &mut PgConnection, agent: AgentId) -> Result<bool, sqlx::Error> {
        let taken = self.taken.lock().get(&agent).cloned();
        match taken {
            None => Ok(false),
            Some(Taken::Committed) => Ok(true),
            Some(Taken::Unanswered(written)) => self.find(db, &written).await,
        }
    }

    /// Whether the transaction that wrote `written`, which has ended, committed.
    async fn find(&self, db: &mut PgConnection, written: &Written) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(AssertSqlSafe(self.sql.find.clone()))
            .bind(written.seq)
            .bind(&written.xid)
            .fetch_one(db)
            .await
    }

    async fn write(
        &self,
        db: &mut PgConnection,
        batch: &Batch,
        id: Uuid,
        taking: &[Uuid],
    ) -> Result<Written, sqlx::Error> {
        let (seq, xid) = sqlx::query_as(AssertSqlSafe(self.sql.write.clone()))
            .bind(&batch.event_agents)
            .bind(&batch.checkpoints)
            .bind(&batch.events)
            .bind(now_millis() as i64)
            .bind(self.owner)
            .bind(id)
            .bind(taking)
            .bind(batch.agents_where(|part| part.finished))
            .fetch_one(db)
            .await?;
        Ok(Written { seq, xid })
    }
}

/// A connection that goes back to the pool only once `settled`. The pool would wait on it for as
/// long as the server does not answer; closing it also ends its transaction.
struct Checkout {
    db: PoolConnection<Postgres>,
    settled: bool,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if !self.settled {
            self.db.close_on_drop();
        }
    }
}
