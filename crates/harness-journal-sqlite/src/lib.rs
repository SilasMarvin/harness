//! Durable SQLite journal. Global sequences start at one; scans are inclusive and cursors
//! store the next sequence to process. Appends are atomic transactions, never partial batches.
//!
//! Several journals, in this process or others, may append to one file, as long as each agent
//! runs in one runtime at a time. A journal that appends an agent's `AgentSpawned` holds an
//! exclusive advisory lock on that agent until it appends the agent's `AgentFinished` or is
//! dropped, so a second runtime spawning or resuming the agent meanwhile fails. A resume that
//! read the journal before another runtime's last writes to the agent fails too, by core's check
//! after its `AgentSpawned`. The lock files live in a directory beside the database, named after
//! it with an `-agents` suffix.
//!
//! The locks have costs. Each running agent, sub-agents included, holds one open file, so the
//! process's open-file limit bounds how many agents can run at once. On Unix a lock file is
//! removed when its agent finishes or the journal drops; elsewhere, and after a crash, it stays,
//! and the directory keeps one empty file per agent. Where the platform does not support file
//! locks, appending an `AgentSpawned` fails, so no agent can be spawned.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::AgentFinished;
use harness_core::AgentId;
use harness_core::AgentSpawned;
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

/// The lock of each agent a journal spawned that has not finished. Only the journal's handles
/// and their appends hold it, never a background task, so dropping the last handle releases
/// the locks at once.
struct Locks {
    path: PathBuf,
    running: Mutex<HashMap<AgentId, File>>,
}

impl Locks {
    fn lock_path(&self, agent: AgentId) -> PathBuf {
        let mut dir = self.path.clone().into_os_string();
        dir.push("-agents");
        PathBuf::from(dir).join(format!("{agent}.lock"))
    }

    /// Lock each of `agents`, or none of them.
    fn claim(&self, agents: &[AgentId]) -> Result<(), Error> {
        let mut running = self.running.lock();
        let mut claimed = Vec::new();
        let result = agents.iter().try_for_each(|&agent| {
            let still_running = || {
                error(format!(
                    "{}: agent {agent} is still running, in this process or another",
                    self.path.display()
                ))
            };
            if running.contains_key(&agent) {
                return Err(still_running());
            }
            let path = self.lock_path(agent);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(error)?;
            }
            let file = loop {
                let file = File::options()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&path)
                    .map_err(error)?;
                match file.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => return Err(still_running()),
                    Err(std::fs::TryLockError::Error(e)) => return Err(error(e)),
                }
                // A holder releasing the lock removes the file first, so a lock taken on a file
                // that is no longer at `path` guards nothing: open the new one.
                if still_at(&file, &path).map_err(error)? {
                    break file;
                }
            };
            running.insert(agent, file);
            claimed.push(agent);
            Ok(())
        });
        if result.is_err() {
            for agent in claimed {
                running.remove(&agent);
            }
        }
        result
    }

    fn release(&self, agents: &[AgentId]) {
        let mut running = self.running.lock();
        for agent in agents {
            if let Some(lock) = running.remove(agent) {
                // Removed while still locked, so whoever opened it meanwhile finds it gone. A
                // process spawned meanwhile can hold the lock a moment past the close, but only
                // on the removed file, so a new claim, which opens a new one, does not wait.
                #[cfg(unix)]
                let _ = std::fs::remove_file(self.lock_path(*agent));
                drop(lock);
            }
        }
    }
}

impl Drop for Locks {
    fn drop(&mut self) {
        let agents: Vec<AgentId> = self.running.get_mut().keys().copied().collect();
        self.release(&agents);
    }
}

/// Whether `file` is the file at `path`. Lock files are removed only on Unix, so elsewhere the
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
    locks: Arc<Locks>,
}

fn error(e: impl std::fmt::Display) -> Error {
    Error::Journal(e.to_string())
}

fn head_of(db: &Connection) -> Result<Option<u64>, Error> {
    db.query_row("SELECT MAX(seq) FROM harness_records", [], |r| r.get(0)).map_err(error)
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
    /// Requires a Tokio runtime. No file watchers or deployed services are used.
    ///
    /// Opening takes no lock. Appending an agent's `AgentSpawned` fails while another journal
    /// holds that agent; see the crate docs.
    pub async fn open(path: impl AsRef<Path>, poll_interval: Duration) -> Result<Self, Error> {
        if poll_interval.is_zero()
            || tokio::time::Instant::now().checked_add(poll_interval).is_none()
        {
            return Err(error("poll interval must be nonzero and representable"));
        }
        let path = path.as_ref().to_path_buf();
        if path == Path::new(":memory:") {
            return Err(error("a file-backed journal is required"));
        }
        let (inner, locks) = tokio::task::spawn_blocking(move || {
            let db = Connection::open(&path).map_err(error)?;
            // Lock files are found by path, so every way of naming the database, through a link
            // or relative to any directory, must find the same ones.
            let path = std::fs::canonicalize(&path).map_err(error)?;
            db.busy_timeout(Duration::from_secs(5)).map_err(error)?;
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
            );",
            )
            .map_err(error)?;
            let (head, _) = watch::channel(Ok(head_of(&db)?));
            let locks = Locks { path, running: Mutex::new(HashMap::new()) };
            Ok::<_, Error>((Arc::new(Inner { db: Mutex::new(db), head }), Arc::new(locks)))
        })
        .await
        .map_err(error)??;
        let weak = Arc::downgrade(&inner);
        tokio::spawn(poll(weak, poll_interval));
        Ok(Self { inner, locks })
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
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<(), Error> {
        let mut spawned = Vec::new();
        let mut finished = Vec::new();
        let events = events
            .iter()
            .map(|event| {
                let agent =
                    event.agent().ok_or_else(|| error("journal event must belong to an agent"))?;
                if !event.durable() {
                    return Err(error("journal event must be durable"));
                }
                if event.as_any().is::<AgentSpawned>() {
                    spawned.push(agent);
                } else if event.as_any().is::<AgentFinished>() {
                    finished.push(agent);
                }
                Ok((agent.to_string(), serde_json::to_string(event.as_ref()).map_err(error)?))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        if events.is_empty() {
            return Ok(());
        }
        let locks = self.locks.clone();
        run(self.inner.clone(), move |inner, db| {
            locks.claim(&spawned)?;
            let committed = insert(db, events).inspect_err(|_| locks.release(&spawned))?;
            locks.release(&finished);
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

/// Insert `events`, as `(agent, event JSON)` pairs, in one transaction. Returns the last sequence.
fn insert(db: &mut Connection, events: Vec<(String, String)>) -> Result<u64, Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
    let timestamp = now_millis();
    for (agent, event) in events {
        tx.execute(
            "INSERT INTO harness_records(agent, ts_millis, event) VALUES (?1, ?2, ?3)",
            params![agent, timestamp, event],
        )
        .map_err(error)?;
    }
    let committed = tx.last_insert_rowid() as u64;
    tx.commit().map_err(error)?;
    Ok(committed)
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
