//! A durable harness-core journal in SQLite that several processes can share and consumers can
//! follow.
//!
//! Scans are inclusive, and cursors store the next sequence to process. Appends are atomic
//! transactions, never partial batches.
//!
//! Several journals, in this process or others, may append to one file, as long as each agent
//! runs in one runtime at a time. A journal that appends an agent's `AgentSpawned` holds that
//! agent until it appends the agent's `AgentFinished` or is dropped, so a second runtime spawning,
//! resuming or finishing the agent meanwhile fails. An `AgentFinished` for an agent whose last
//! record is already its `AgentFinished` fails too, so an agent finishes once however many runtimes
//! close it out. A resume that read the journal before another runtime's last writes to the agent
//! fails too.
//!
//! A new agent's `AgentSpawned` fails with [`Error::AlreadyJournaled`] when the database already
//! holds a record of that agent. The check runs in the append's transaction, which holds the
//! database's write lock, so of several journals in any processes starting one agent, exactly one
//! succeeds. One that waits longer than its `busy_timeout` for the lock fails with
//! [`Error::Journal`] instead, which says nothing about whether the agent was started.
//!
//! A journal records the agents it holds in the database under an owner id, and holds an
//! exclusive advisory lock on the owner file `<database>-owners/<id>.lock`. An agent is held while
//! its owner's file is locked, so the operating system releases a crashed process's agents. Each
//! journal that has spawned an agent keeps one file open, however many agents it runs. On Unix an
//! owner file is removed when its journal drops, or when a claim finds that its journal crashed;
//! elsewhere it stays, one empty file per journal that spawned. Where the platform does not
//! support file locks, appending an `AgentSpawned` fails, so no agent can be spawned.
//!
//! A failed commit can leave it unknown whether its batch landed: reopen the journal before
//! retrying an append whose duplication matters. Reads fetch pages of at most 64 records and hold
//! no transaction while a consumer waits. `load_resume` finds the newest context checkpoint by an
//! index, so it reads nothing that checkpoint covers.
//!
//! Records are removed only on request. [`SqliteJournal::remove_superseded`] removes the messages,
//! interrupts and checkpoints an agent's newest context checkpoint supersedes, and may run at any
//! time, while the agent runs included. [`SqliteJournal::remove_agent`] removes a finished agent
//! that nothing will resume; abandon an orphan with `Harness::abandon` first. A resume that read
//! an agent before `remove_agent` removed it fails. Sequences are never reused and `head` never
//! regresses. A consumer following the journal misses records removed before it reads them, so to
//! keep one complete, remove an agent's records only once that consumer's cursor is past them.
//! Removed records' pages are reused by later appends; the file does not shrink.

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::ConsumerCursors;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::Record;
use harness_core::now_millis;
use parking_lot::Mutex;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::TransactionBehavior;
use rusqlite::params;
use tokio::sync::watch;

const PAGE: usize = 64;

struct Inner {
    db: Mutex<Connection>,
    head: watch::Sender<Result<Option<u64>, Error>>,
}

/// This journal's owner lock, taken when it first spawns an agent. Only the journal's handles and
/// their appends hold it, never a background task, so dropping the last handle releases it at
/// once.
struct Owners {
    /// The database's canonical path.
    path: PathBuf,
    held: Mutex<Option<Owner>>,
}

/// An owner id and the locked file that keeps it alive.
struct Owner {
    id: String,
    file: File,
}

impl Owners {
    fn file(&self, id: &str) -> PathBuf {
        let mut dir = self.path.clone().into_os_string();
        dir.push("-owners");
        PathBuf::from(dir).join(format!("{id}.lock"))
    }

    /// This journal's owner id, if it has taken one.
    fn held(&self) -> Option<String> {
        self.held.lock().as_ref().map(|owner| owner.id.clone())
    }

    /// This journal's owner id, creating and locking its file the first time. Taking an id
    /// removes from `tx` the rows of every owner no longer alive, so the table holds little but
    /// the agents of live journals.
    fn take(&self, tx: &rusqlite::Transaction<'_>) -> Result<String, Error> {
        let mut held = self.held.lock();
        if let Some(owner) = held.as_ref() {
            return Ok(owner.id.clone());
        }
        let mut query = tx.prepare("SELECT DISTINCT owner FROM harness_running").map_err(error)?;
        let owners = query.query_map([], |r| r.get::<_, String>(0)).map_err(error)?;
        for owner in owners.collect::<Result<Vec<_>, _>>().map_err(error)? {
            // An owner `alive` cannot read is left for a claim of its agents to report.
            if let Ok(false) = self.alive(&owner) {
                tx.execute("DELETE FROM harness_running WHERE owner = ?1", [owner])
                    .map_err(error)?;
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let path = self.file(&id);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(error)?;
        }
        let file = File::options().create_new(true).write(true).open(&path).map_err(error)?;
        file.try_lock().map_err(error)?;
        *held = Some(Owner { id: id.clone(), file });
        Ok(id)
    }

    /// Whether the journal that took owner id `owner` still holds its agents: its file is still
    /// locked, and is still the one at its path. Fails for a value that is not an owner id, which
    /// only a corrupted database holds, rather than use it as a file name.
    fn alive(&self, owner: &str) -> Result<bool, Error> {
        let id = uuid::Uuid::parse_str(owner).map_err(|_| {
            error(format!(
                "{}: harness_running names {owner:?} as an owner, which is not an owner id",
                self.path.display()
            ))
        })?;
        let path = self.file(&id.to_string());
        let file = match File::options().write(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(error(e)),
        };
        match file.try_lock() {
            // Its journal crashed: the operating system released the lock and left the file.
            Ok(()) => {
                #[cfg(unix)]
                if still_at(&file, &path).map_err(error)? {
                    let _ = std::fs::remove_file(&path);
                }
                Ok(false)
            }
            // A journal removes its file before releasing it, so a file no longer at its path
            // belongs to a journal that has dropped, whatever process still shares its lock.
            Err(std::fs::TryLockError::WouldBlock) => still_at(&file, &path).map_err(error),
            Err(std::fs::TryLockError::Error(e)) => Err(error(e)),
        }
    }

    /// Take `spawned` for this journal and release `finished`, inside `tx`. Fails, taking none,
    /// if a live journal holds any of `spawned`, a live journal other than this one holds any of
    /// `finished`, or one of `finished` that no journal holds has no records or has already
    /// finished.
    fn update(
        &self,
        tx: &rusqlite::Transaction<'_>,
        spawned: &[AgentId],
        finished: &[AgentId],
    ) -> Result<(), Error> {
        let me = if spawned.is_empty() { self.held() } else { Some(self.take(tx)?) };
        for agent in spawned {
            let me = me.as_deref().expect("spawning takes an owner id");
            self.check_not_running(tx, *agent)?;
            tx.execute(
                "INSERT OR REPLACE INTO harness_running(agent, owner) VALUES (?1, ?2)",
                params![agent.to_string(), me],
            )
            .map_err(error)?;
        }
        for agent in finished {
            let owner: Option<String> = tx
                .query_row(
                    "SELECT owner FROM harness_running WHERE agent = ?1",
                    [agent.to_string()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(error)?;
            match owner {
                Some(owner) if me.as_deref() == Some(owner.as_str()) => {
                    tx.execute("DELETE FROM harness_running WHERE agent = ?1", [agent.to_string()])
                        .map_err(error)?;
                }
                Some(owner) if self.alive(&owner)? => {
                    return Err(error(format!(
                        "{}: agent {agent} is running in another runtime",
                        self.path.display()
                    )));
                }
                _ => match last_event(tx, *agent)?.as_deref() {
                    None => {
                        return Err(error(format!(
                            "{}: agent {agent} has no records",
                            self.path.display()
                        )));
                    }
                    Some("agent_finished") => {
                        return Err(error(format!(
                            "{}: agent {agent} has already finished",
                            self.path.display()
                        )));
                    }
                    Some(_) => {}
                },
            }
        }
        Ok(())
    }

    /// Fails if a live journal, this one included, holds `agent`. Removes from `tx` the rows of a
    /// dead owner that held it.
    fn check_not_running(
        &self,
        tx: &rusqlite::Transaction<'_>,
        agent: AgentId,
    ) -> Result<(), Error> {
        let owner: Option<String> = tx
            .query_row(
                "SELECT owner FROM harness_running WHERE agent = ?1",
                [agent.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(error)?;
        let Some(owner) = owner else { return Ok(()) };
        if self.held().as_deref() == Some(owner.as_str()) || self.alive(&owner)? {
            return Err(error(format!(
                "{}: agent {agent} is still running, in this process or another",
                self.path.display()
            )));
        }
        tx.execute("DELETE FROM harness_running WHERE owner = ?1", [owner]).map_err(error)?;
        Ok(())
    }
}

/// The tag of `agent`'s last record in `tx`, `None` when it has no records.
fn last_event(tx: &rusqlite::Transaction<'_>, agent: AgentId) -> Result<Option<String>, Error> {
    tx.query_row(
        "SELECT json_extract(event, '$.event') FROM harness_records WHERE agent = ?1
        ORDER BY seq DESC LIMIT 1",
        [agent.to_string()],
        |r| r.get(0),
    )
    .optional()
    .map_err(error)
}

/// Whether `tx` holds any record of `agent`.
fn has_records(tx: &rusqlite::Transaction<'_>, agent: AgentId) -> Result<bool, Error> {
    tx.query_row(
        "SELECT 1 FROM harness_records WHERE agent = ?1 LIMIT 1",
        [agent.to_string()],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(error)
}

impl Drop for Owners {
    fn drop(&mut self) {
        if let Some(owner) = self.held.get_mut().take() {
            // Removed while still locked, so whoever opens it meanwhile finds it gone. A process
            // spawned meanwhile can share the lock a moment past the close, but only on the
            // removed file, which `alive` reads as released.
            #[cfg(unix)]
            let _ = std::fs::remove_file(self.file(&owner.id));
            drop(owner.file);
        }
    }
}

/// Whether `file` is the file at `path`. Owner files are removed only on Unix, so elsewhere the
/// file at the path never changes.
fn still_at(file: &File, path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (held, current) = match (file.metadata(), std::fs::metadata(path)) {
            (Ok(held), Ok(current)) => (held, current),
            (_, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            (Err(e), _) | (_, Err(e)) => return Err(e),
        };
        Ok((held.dev(), held.ino()) == (current.dev(), current.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        Ok(true)
    }
}

/// A journal in one SQLite file, which also implements [`JournalRead`] and [`ConsumerCursors`].
/// Clones share one connection.
#[derive(Clone)]
pub struct SqliteJournal {
    inner: Arc<Inner>,
    owners: Arc<Owners>,
}

fn error(e: impl std::fmt::Display) -> Error {
    Error::Journal(e.to_string())
}

/// The highest sequence ever committed, which removing records does not lower.
fn head_of(db: &Connection) -> Result<Option<u64>, Error> {
    db.query_row("SELECT seq FROM sqlite_sequence WHERE name = 'harness_records'", [], |r| r.get(0))
        .optional()
        .map_err(error)
}

fn publish(inner: &Inner, value: Result<Option<u64>, Error>) {
    inner.head.send_if_modified(|old| {
        if matches!((&*old, &value), (Ok(a), Ok(b)) if a == b) {
            return false;
        }
        *old = value;
        true
    });
}

async fn run<T: Send + 'static>(
    inner: Arc<Inner>,
    f: impl FnOnce(&Inner, &mut Connection) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(move || {
        let mut db = inner.db.lock();
        if !db.is_autocommit() {
            return Err(error("connection has an unfinished transaction; reopen the journal"));
        }
        let result = f(&inner, &mut db);
        if !db.is_autocommit() {
            return Err(error("transaction cleanup failed; reopen the journal"));
        }
        result
    })
    .await
    .map_err(error)?
}

impl SqliteJournal {
    /// Open a file-backed journal. WAL and FULL synchronous commits provide durability;
    /// another process's commits appear on `head` within `poll_interval` plus query time.
    /// A statement that finds the database locked by another connection waits up to
    /// `busy_timeout`, at most `i32::MAX` milliseconds, then fails.
    /// Requires a Tokio runtime. No file watchers or deployed services are used.
    ///
    /// Opening takes no lock. Appending an agent's `AgentSpawned` fails while another journal
    /// holds that agent; see the crate docs.
    pub async fn open(
        path: impl AsRef<Path>,
        poll_interval: Duration,
        busy_timeout: Duration,
    ) -> Result<Self, Error> {
        if poll_interval.is_zero()
            || tokio::time::Instant::now().checked_add(poll_interval).is_none()
        {
            return Err(error("poll interval must be nonzero and representable"));
        }
        if busy_timeout.as_millis() > i32::MAX as u128 {
            return Err(error("busy timeout must be at most i32::MAX milliseconds"));
        }
        let path = path.as_ref().to_path_buf();
        if path == Path::new(":memory:") {
            return Err(error("a file-backed journal is required"));
        }
        let (inner, owners) = tokio::task::spawn_blocking(move || {
            let db = Connection::open(&path).map_err(error)?;
            // Owner files are found by path, so every way of naming the database, through a link
            // or relative to any directory, must find the same ones.
            let path = std::fs::canonicalize(&path).map_err(error)?;
            db.busy_timeout(busy_timeout).map_err(error)?;
            let mode: String =
                db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)).map_err(error)?;
            if mode != "wal" {
                return Err(error("journal requires a file supporting WAL"));
            }
            db.pragma_update(None, "synchronous", "FULL").map_err(error)?;
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS harness_records (
                seq INTEGER PRIMARY KEY AUTOINCREMENT CHECK(seq > 0 AND seq < 9223372036854775807),
                agent TEXT NOT NULL, ts_millis INTEGER NOT NULL, event TEXT NOT NULL
            ); CREATE INDEX IF NOT EXISTS harness_records_agent ON harness_records(agent, seq);
            CREATE INDEX IF NOT EXISTS harness_context_checkpoints ON harness_records(agent, seq)
                WHERE json_extract(event, '$.event') = 'context_checkpoint';
            CREATE TABLE IF NOT EXISTS harness_consumer_cursors (
                name TEXT PRIMARY KEY NOT NULL, next_seq INTEGER NOT NULL CHECK(next_seq >= 0)
            );
            CREATE TABLE IF NOT EXISTS harness_running (
                agent TEXT PRIMARY KEY NOT NULL, owner TEXT NOT NULL
            );",
            )
            .map_err(error)?;
            let (head, _) = watch::channel(Ok(head_of(&db)?));
            let owners = Owners { path, held: Mutex::new(None) };
            Ok::<_, Error>((Arc::new(Inner { db: Mutex::new(db), head }), Arc::new(owners)))
        })
        .await
        .map_err(error)??;
        let weak = Arc::downgrade(&inner);
        tokio::spawn(poll(weak, poll_interval));
        Ok(Self { inner, owners })
    }

    /// Remove every record of `agent`, which must be finished and not running in any runtime.
    /// Returns how many records were removed. Afterwards the journal holds nothing for `agent`:
    /// `load` is empty, `agents` omits it, and resuming or abandoning it fails with
    /// [`Error::NotJournaled`]. Its sub-agents are separate agents and are not removed.
    ///
    /// Fails with [`Error::NotJournaled`] when the journal holds nothing for `agent`, and with
    /// [`Error::Journal`] while a live journal, this one included, holds the agent (it is running)
    /// or while it is open (its last record is not its `AgentFinished`; abandon an orphan with
    /// `Harness::abandon` first).
    pub async fn remove_agent(&self, agent: AgentId) -> Result<u64, Error> {
        let owners = self.owners.clone();
        run(self.inner.clone(), move |_, db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
            owners.check_not_running(&tx, agent)?;
            match last_event(&tx, agent)?.as_deref() {
                None => return Err(Error::NotJournaled(agent)),
                Some("agent_finished") => {}
                Some(_) => {
                    return Err(error(format!(
                        "{}: agent {agent} is open; abandon it before removing it",
                        owners.path.display()
                    )));
                }
            }
            let removed = tx
                .execute("DELETE FROM harness_records WHERE agent = ?1", [agent.to_string()])
                .map_err(error)?;
            tx.commit().map_err(error)?;
            Ok(removed as u64)
        })
        .await
    }

    /// Remove the `MessageAppended`, `AgentInterrupted` and `ContextCheckpoint` records of `agent`
    /// that precede its newest `ContextCheckpoint`: the records that checkpoint supersedes.
    /// Returns how many were removed; 0 when the agent has no checkpoint. Every other record is
    /// kept, its `AgentSpawned`, `AgentFinished`, `ModelCallCompleted` and custom events
    /// included, so [`history`](harness_core::history), [`is_open`](harness_core::is_open) and
    /// `load_resume` return the same for the agent before and after, and a policy still reads
    /// back what it recorded. Allowed while the agent runs.
    ///
    /// A reply journaled before model calls were journaled has no `ModelCallCompleted`: its usage
    /// is only on its `MessageAppended`. Removing such replies lowers what
    /// [`usage`](harness_core::usage) reads for the agent.
    pub async fn remove_superseded(&self, agent: AgentId) -> Result<u64, Error> {
        run(self.inner.clone(), move |_, db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
            let removed = tx
                .execute(
                    "DELETE FROM harness_records WHERE agent = ?1
                    AND seq < (SELECT MAX(seq) FROM harness_records WHERE agent = ?1
                        AND json_extract(event, '$.event') = 'context_checkpoint')
                    AND json_extract(event, '$.event')
                        IN ('message_appended', 'interrupted', 'context_checkpoint')",
                    [agent.to_string()],
                )
                .map_err(error)?;
            tx.commit().map_err(error)?;
            Ok(removed as u64)
        })
        .await
    }

    fn records(
        &self,
        from: u64,
        agent: Option<AgentId>,
        resume: bool,
    ) -> BoxStream<'static, Result<Record, Error>> {
        let inner = self.inner.clone();
        Box::pin(async_stream::try_stream! {
            let (from, upper) = run(inner.clone(), move |_, db| {
                if resume {
                    db.query_row("SELECT COALESCE((SELECT MAX(seq) FROM harness_records
                        WHERE agent = ?1 AND json_extract(event, '$.event') = 'context_checkpoint'), 0),
                        (SELECT MAX(seq) FROM harness_records)", [agent.map(|a| a.to_string())],
                        |r| Ok((r.get::<_, u64>(0)?, r.get::<_, Option<u64>>(1)?))).map_err(error)
                } else { Ok((from, head_of(db)?)) }
            }).await?;
            if let Some(upper) = upper {
                let mut next = from;
                while next <= upper {
                    let page = run(inner.clone(), move |_, db| {
                        let sql = if agent.is_some() {
                            "SELECT seq, ts_millis, event FROM harness_records WHERE seq >= ?1 AND seq <= ?2 AND agent = ?3 ORDER BY seq LIMIT ?4"
                        } else {
                            "SELECT seq, ts_millis, event FROM harness_records WHERE seq >= ?1 AND seq <= ?2 AND ?3 IS NULL ORDER BY seq LIMIT ?4"
                        };
                        let mut query = db.prepare(sql).map_err(error)?;
                        let rows = query.query_map(params![next, upper, agent.map(|a| a.to_string()), PAGE], |row| {
                            Ok((row.get::<_,u64>(0)?, row.get::<_,u64>(1)?, row.get::<_,String>(2)?))
                        }).map_err(error)?;
                        rows.map(|row| {
                            let (seq, ts_millis, text) = row.map_err(error)?;
                            let event: serde_json::Value = serde_json::from_str(&text).map_err(error)?;
                            serde_json::from_value::<Record>(serde_json::json!({"seq":seq,"ts_millis":ts_millis,"event":event})).map_err(error)
                        }).collect::<Result<Vec<_>, Error>>()
                    }).await?;
                    if page.is_empty() { break; }
                    for record in page {
                        next = record.seq + 1;
                        yield record;
                    }
                }
            }
        })
    }
}

async fn poll(weak: Weak<Inner>, interval: Duration) {
    loop {
        tokio::time::sleep(interval).await;
        let Some(inner) = weak.upgrade() else { break };
        if let Err(e) = run(inner.clone(), |inner, db| {
            let head = head_of(db)?;
            publish(inner, Ok(head));
            Ok(())
        })
        .await
        {
            publish(&inner, Err(e));
        }
    }
}

#[async_trait]
impl Journal for SqliteJournal {
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        let mut spawned = Vec::new();
        let mut started = Vec::new();
        let mut finished = Vec::new();
        let events = events
            .iter()
            .map(|event| {
                let agent =
                    event.agent().ok_or_else(|| error("journal event must belong to an agent"))?;
                if !event.is_durable() {
                    return Err(error("journal event must be durable"));
                }
                match &**event {
                    Event::AgentSpawned(event) => {
                        spawned.push(agent);
                        if !event.resumed {
                            started.push(agent);
                        }
                    }
                    Event::AgentFinished(_) => finished.push(agent),
                    _ => {}
                }
                Ok((agent.to_string(), serde_json::to_string(event.as_ref()).map_err(error)?))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        if events.is_empty() {
            return Ok(());
        }
        let owners = self.owners.clone();
        run(self.inner.clone(), move |inner, db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
            for agent in started {
                if has_records(&tx, agent)? {
                    return Err(Error::AlreadyJournaled(agent));
                }
            }
            owners.update(&tx, &spawned, &finished)?;
            let committed = insert(&tx, events)?;
            tx.commit().map_err(error)?;
            publish(inner, Ok(Some(committed)));
            Ok(())
        })
        .await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.records(0, Some(agent), false)
    }

    fn load_resume(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.records(0, Some(agent), true)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>> {
        let inner = self.inner.clone();
        Box::pin(async_stream::try_stream! {
            let agents = run(inner, |_, db| {
                let mut query = db
                    .prepare("SELECT agent FROM harness_records GROUP BY agent ORDER BY MIN(seq)")
                    .map_err(error)?;
                let rows = query.query_map([], |row| row.get::<_, String>(0)).map_err(error)?;
                rows.map(|agent| agent.map_err(error)?.parse::<AgentId>().map_err(error))
                    .collect::<Result<Vec<_>, Error>>()
            })
            .await?;
            for agent in agents { yield agent; }
        })
    }
}

/// Insert `events`, as `(agent, event JSON)` pairs, in `tx`. Returns the last sequence.
fn insert(tx: &rusqlite::Transaction<'_>, events: Vec<(String, String)>) -> Result<u64, Error> {
    let timestamp = now_millis();
    for (agent, event) in events {
        tx.execute(
            "INSERT INTO harness_records(agent, ts_millis, event) VALUES (?1, ?2, ?3)",
            params![agent, timestamp, event],
        )
        .map_err(error)?;
    }
    Ok(tx.last_insert_rowid() as u64)
}

impl JournalRead for SqliteJournal {
    fn scan(&self, from_seq: u64) -> BoxStream<'static, Result<Record, Error>> {
        self.records(from_seq, None, false)
    }
    fn head(&self) -> watch::Receiver<Result<Option<u64>, Error>> {
        self.inner.head.subscribe()
    }
}

fn valid_name(name: &str) -> Result<(), Error> {
    if name.is_empty() { Err(error("cursor name must be nonempty")) } else { Ok(()) }
}

#[async_trait]
impl ConsumerCursors for SqliteJournal {
    async fn cursor(&self, name: &str) -> Result<Option<u64>, Error> {
        valid_name(name)?;
        let name = name.to_owned();
        run(self.inner.clone(), move |_, db| {
            db.query_row(
                "SELECT next_seq FROM harness_consumer_cursors WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .optional()
            .map_err(error)
        })
        .await
    }
    async fn advance_cursor(&self, name: &str, next_seq: u64) -> Result<u64, Error> {
        valid_name(name)?;
        let name = name.to_owned();
        run(self.inner.clone(), move |_, db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
            let limit = head_of(&tx)?.map_or(0, |n| n + 1);
            if next_seq > limit {
                return Err(error("cursor exceeds committed head plus one"));
            }
            tx.execute(
                "INSERT INTO harness_consumer_cursors(name, next_seq) VALUES (?1, ?2)
                ON CONFLICT(name) DO UPDATE SET next_seq = MAX(next_seq, excluded.next_seq)",
                params![name, next_seq],
            )
            .map_err(error)?;
            let stored = tx
                .query_row(
                    "SELECT next_seq FROM harness_consumer_cursors WHERE name = ?1",
                    [name],
                    |r| r.get(0),
                )
                .map_err(error)?;
            tx.commit().map_err(error)?;
            Ok(stored)
        })
        .await
    }
}
