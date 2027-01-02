//! A durable harness-core journal in PostgreSQL that processes on several machines can share.
//!
//! ```no_run
//! # async fn open() -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! use harness_core::Harness;
//! use harness_journal_postgres::PostgresJournal;
//! use harness_journal_postgres::Schema;
//! use sqlx::postgres::PgPoolOptions;
//!
//! let pool = PgPoolOptions::new().connect(&std::env::var("DATABASE_URL")?).await?;
//! let schema = Schema::new("agents")?;
//! schema.setup(&pool).await?;
//! let journal = PostgresJournal::open(pool, &schema, Duration::from_secs(30)).await?;
//! let harness = Harness::builder(Arc::new(journal)).build();
//! # Ok(())
//! # }
//! ```
//!
//! # The database
//!
//! PostgreSQL 13 or newer, in the UTF-8 encoding. The journal takes the program's own `PgPool`, so
//! TLS, credentials and the number of connections are the program's to choose. This crate enables
//! none of sqlx's TLS features; enable one on the program's own `sqlx` dependency. An append holds
//! one connection while it runs, and a read holds one only during each query.
//!
//! [`Schema::setup`] creates the tables, and [`Schema::sql`] is what it runs, for a program with
//! migrations of its own. A program that only opens the journal needs `USAGE` on the schema,
//! `SELECT` on its tables, `INSERT` on `harness_agents` and `harness_records`, and `UPDATE` on
//! `harness_agents`.
//!
//! # What an append guarantees
//!
//! - **`Ok` means durable.** An append is one transaction, and returns once the server has flushed
//!   its commit to disk, also where `synchronous_commit` is `off` for the server, the database or
//!   the role. A server that runs with `fsync` off can lose it all the same, and so can a failover
//!   to a standby that is not synchronous.
//! - **All or nothing.** The journal holds all of an append's events or none of them.
//! - **Transient failures are retried.** While the server is unreachable, starting, stopping or out
//!   of a resource, an append tries again until the timeout given to [`PostgresJournal::open`] has
//!   passed. It never appends its events twice: when the connection is lost during the commit, the
//!   next attempt first finds out whether the commit took effect.
//! - **An error says what it kept.** An append that fails has appended nothing, except where its
//!   error says that its commit got no answer: then the journal may hold its events. Load the agent
//!   to find out.
//! - **Cancel-safe.** Once its future has been polled, an append runs to its end even if the future
//!   is dropped, and before any append for the same agent of the same journal polled after it.
//!
//! An append refuses an event [`Event::to_json`] refuses, so what is written loads again. No error
//! quotes an event or a credential.
//!
//! # Several journals on one schema
//!
//! Any number of journals, in any processes, may append at once, and appends for different agents
//! do not wait for each other. Each open journal is an owner, and each agent has one owner:
//!
//! - An append with an agent's `AgentSpawned`, new or resumed, takes the agent.
//! - An append for an agent this journal has not taken before takes it too. That is how
//!   [`Harness::abandon`](harness_core::Harness::abandon) finishes an agent whose process died.
//! - Once another journal has taken an agent from this one, every append for it here fails with
//!   [`Error::HeldElsewhere`] and appends nothing, until this journal resumes it.
//! - A journal that has appended an agent's `AgentFinished` has given the agent up. An
//!   `AgentFinished` for an agent whose last run has ended with no work left fails.
//!
//! **The newest owner wins, even over a live process.** There are no leases, and nothing here knows
//! whether an agent's process still runs. Resuming an agent that runs in another process ends it
//! there: its next append fails, and so the agent does, with [`Error::HeldElsewhere`]. Abandoning
//! it from another process does the same, and leaves it finished. A process that resumes the agent
//! on that error takes it back, and the two then take it from each other for as long as both do. A
//! process learns that it has lost an agent only from that failed append, so until then its model
//! and tool calls go on. Resume or abandon only what the program knows to be stopped.
//!
//! A new agent's `AgentSpawned` fails with [`Error::AlreadyJournaled`] when the journal holds a
//! record of the agent, and a resume's with [`Error::StaleResume`] when the agent has a newer
//! record than the resume read. So of several processes starting one agent, or resuming it from the
//! same records, exactly one succeeds.
//!
//! These rules are between open journals. Runtimes that share one, clones included, are one owner,
//! and nothing refuses one of them an agent that another runs. Several
//! [`Harness`](harness_core::Harness)es may share one if no two ever run the same agent at once,
//! sub-agents included; otherwise give each a journal of its own.
//!
//! # Reading
//!
//! Reads see committed records only, up to the newest when the stream is first read. They fetch
//! pages, and hold no connection or transaction while a consumer waits. `load_resume` finds the
//! newest context checkpoint by an index, and `load_from` and `load_back` the record they start at.
//! `last_run` reads the agent's row and at most one record, however long its history.
//! `agents_with_work_left` reads an index that holds no other agents. It can't tell whether an
//! agent it lists runs in another process, so resume only those the program knows to be stopped.
//! A query that fails is retried as an append is. A record that does not load is an error naming
//! its sequence, after the records before it.
//!
//! There is no ordered read across agents yet: this journal does not implement
//! [`JournalRead`](harness_core::JournalRead). Sequences rise within each agent, but an append can
//! commit after one with higher sequences for other agents, so a consumer that follows the table by
//! sequence misses records.

mod append;
mod error;
mod read;
mod retry;
mod schema;
mod turns;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::LastRun;
use harness_core::Record;
use sqlx::PgPool;
use tokio::time::Instant;

use crate::append::Batch;
use crate::append::Writer;
use crate::error::error;
use crate::read::From;
use crate::read::Reader;
pub use crate::schema::Schema;

/// A journal in one schema of a PostgreSQL database. Clones share the journal and are one owner;
/// see the [crate docs](crate#several-journals-on-one-schema).
#[derive(Clone)]
pub struct PostgresJournal {
    writer: Arc<Writer>,
    reader: Reader,
    timeout: Duration,
}

impl PostgresJournal {
    /// Open the journal in `schema`, as a new owner. An append, and each query of a read, that
    /// meets a transient failure tries again until `timeout` has passed since it was asked for,
    /// then fails. `timeout` includes the wait for a connection from `pool`.
    ///
    /// Fails with [`Error::Journal`] when [`Schema::setup`] has not run, when the schema holds the
    /// tables of an incompatible version, when the database cannot be reached, and for a `timeout`
    /// that is zero or more than `i32::MAX` milliseconds.
    pub async fn open(pool: PgPool, schema: &Schema, timeout: Duration) -> Result<Self, Error> {
        if timeout.is_zero() || timeout.as_millis() > i32::MAX as u128 {
            return Err(error("the timeout must be nonzero and at most i32::MAX milliseconds"));
        }
        let checked = async { schema.check(&mut *pool.acquire().await?).await }.await;
        checked.map_err(|failure| failure.into_error("opening the journal failed"))?;
        Ok(Self {
            writer: Arc::new(Writer::new(pool.clone(), schema, timeout)),
            reader: Reader::new(pool, schema, timeout),
            timeout,
        })
    }
}

#[async_trait]
impl Journal for PostgresJournal {
    /// See the [crate docs](crate#what-an-append-guarantees) for what this guarantees. Needs a
    /// Tokio runtime.
    ///
    /// Fails with [`Error::Journal`], appending nothing, for an event that is not durable, that
    /// belongs to no agent, or that [`Event::to_json`] refuses, for an agent another journal took
    /// from this one, and for an `AgentFinished` of an agent that has finished with no work left.
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        let deadline = Instant::now() + self.timeout;
        let batch = Batch::of(events)?;
        // Taken in the first poll. The turns before it end by their own deadlines, which are no
        // later than this one's.
        let mut turn = self.writer.turns.take(batch.agents());
        let writer = self.writer.clone();
        let appending = tokio::spawn(async move {
            turn.come().await;
            writer.append(batch, deadline).await
        });
        appending.await.unwrap_or_else(|_| {
            Err(error("an append's task did not finish, so its events may have been appended"))
        })
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.load_from(agent, 0)
    }

    fn load_from(
        &self,
        agent: AgentId,
        from_seq: u64,
    ) -> BoxStream<'static, Result<Record, Error>> {
        self.reader.clone().records(agent, From::Seq(from_seq))
    }

    fn load_back(
        &self,
        agent: AgentId,
        before: Option<u64>,
    ) -> BoxStream<'static, Result<Record, Error>> {
        self.reader.clone().back(agent, before)
    }

    fn load_resume(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.reader.clone().records(agent, From::NewestCheckpoint)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>> {
        self.reader.clone().agents()
    }

    async fn last_run(&self, agent: AgentId) -> Result<Option<LastRun>, Error> {
        self.reader.last_run(agent).await
    }

    fn agents_with_work_left(&self) -> BoxStream<'_, Result<AgentId, Error>> {
        self.reader.clone().with_work_left()
    }
}
