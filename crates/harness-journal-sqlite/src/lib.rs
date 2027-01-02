//! A durable harness-core journal in SQLite that several processes can share and consumers can
//! follow.
//!
//! # What an append guarantees
//!
//! - **`Ok` means durable.** An append is one transaction, committed in WAL mode with `synchronous`
//!   set to `FULL`, so its commit is synced before it returns.
//! - **All or nothing.** If the process or the machine stops during an append, opening the database
//!   again finds either all of its events or none of them.
//! - **Failure keeps nothing.** An append that waits longer than `busy_timeout` for another
//!   connection's lock fails too. The exception is a commit that fails while it is being synced,
//!   which its error says: no journal sees its events, and the next append replaces them, but if
//!   the database is closed or the machine stops before then, opening it again may find all of
//!   them.
//! - **Cancel-safe.** Once its future has been polled, an append completes even if the future is
//!   dropped, and before any append of the same journal polled after it.
//!
//! An append refuses an event [`Event::to_json`] refuses, so what is written loads again. It also
//! fails once another program has emptied the database file or, on Unix, deleted or replaced it.
//!
//! # The files
//!
//! While a journal is open the database is several files: the database, its `-wal`, which holds
//! the newest records, and its `-shm`. Copy or move them only when every journal is closed. WAL
//! mode needs all of a database's processes on one machine. Two more hold no records:
//! `<database>-turns`, an empty file every journal opens, and the directory `<database>-owners`,
//! made when a journal first spawns an agent. Both are used by the locks described below and stay
//! when every journal is closed; delete them only then.
//!
//! Opening fails for a file that is not a database, and leaves it as it was. Opening a SQLite
//! database that holds something else adds this journal's tables to it.
//!
//! # Several journals on one file
//!
//! Several journals, in this process or others, may append to one file, as long as each agent
//! runs in one runtime at a time. A journal that appends an agent's `AgentSpawned` holds that
//! agent until it appends the agent's `AgentFinished` or is dropped, so a second runtime spawning,
//! resuming or finishing the agent meanwhile fails with [`Error::HeldElsewhere`]. An
//! `AgentFinished` is the last thing a runtime writes for an agent, so a journal no longer holds
//! the agent after an append with one that failed either: this journal can spawn, resume or finish
//! the agent at once, and others can once this one has committed anything. An `AgentFinished` for
//! an agent whose last record is already its `AgentFinished` fails too, so an agent finishes once
//! however many runtimes close it out.
//!
//! A new agent's `AgentSpawned` fails with [`Error::AlreadyJournaled`] when the database already
//! holds a record of that agent. A resume's fails with [`Error::StaleResume`] when the agent has a
//! newer record than the resume read, or has been removed. Both checks run in the append's
//! transaction, which holds the database's write lock, so of several journals in any processes
//! starting one agent, or resuming it from the same records, exactly one succeeds. One that waits
//! longer than its `busy_timeout` for the lock fails with [`Error::Journal`] instead, which says
//! nothing about whether another journal has the agent.
//!
//! These checks are between journals. Runtimes that share one open journal are one holder to them,
//! and two of those can both resume an agent. Several [`Harness`](harness_core::Harness)es may
//! share one if no two ever run the same agent at once, sub-agents included; otherwise give each a
//! journal of its own.
//!
//! Journals write in turn, however much one of them has to write: the next to have the database's
//! write lock holds an advisory lock on the file `<database>-turns` until it has it.
//!
//! A journal records the agents it holds in the database under an owner id, and holds an
//! exclusive advisory lock on the owner file `<database>-owners/<id>.lock`. An agent is held while
//! its owner's file is locked, so the operating system releases a crashed process's agents. A
//! deleted owner file reads as released, so leave them alone while journals are open. On Unix an
//! owner file is removed when its journal drops, or when a claim finds that its journal crashed;
//! elsewhere it stays, one empty file per journal that spawned. Where the platform does not
//! support file locks, opening a journal fails.
//!
//! Besides what SQLite opens, a journal keeps `<database>-turns` open and, once it has spawned an
//! agent, its owner file, however many agents it runs.
//!
//! # Reading and following
//!
//! Reads see committed records only. They fetch pages of at most 64 records and hold no
//! transaction while a consumer waits; `load_resume` instead reads all it returns from one
//! committed state, from the newest context checkpoint on, which it finds by an index. A record
//! that does not load is an error naming its sequence, after the records before it, so a consumer
//! can scan on from the next one.
//!
//! Scans are inclusive, and cursors store the next sequence to process. A journal learns of
//! another process's commits by polling. A poll that fails, as when the database stays locked past
//! `busy_timeout`, is reported on `head`, which ends every `tail`; start a new one at the next
//! sequence.
//!
//! # Removing records
//!
//! Records are removed only on request. [`SqliteJournal::remove_superseded`] removes the messages,
//! interrupts and checkpoints an agent's newest context checkpoint supersedes, but for a reply that
//! alone holds its usage, and may run at any time, while the agent runs included.
//! [`SqliteJournal::remove_agent`] removes a finished agent that nothing will resume; abandon an
//! orphan with `Harness::abandon` first. A resume that read an agent before `remove_agent` removed
//! it fails; `remove_superseded` keeps an agent's newest record, so it fails none. Sequences are
//! never reused and `head` never regresses. A consumer following the journal misses records removed
//! before it reads them, so to keep one complete, remove an agent's records only once that
//! consumer's cursor is past them. Removed records' pages are reused by later appends; the file
//! does not shrink.

use std::collections::HashSet;
use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::ConsumerCursors;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::LastRun;
use harness_core::Record;
use harness_core::now_millis;
use parking_lot::Mutex;
use rusqlite::Connection;
use rusqlite::ErrorCode;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension;
use rusqlite::TransactionBehavior;
use rusqlite::params;
use tokio::sync::watch;

const PAGE: usize = 64;

/// The largest sequence the schema admits.
const MAX_SEQ: u64 = i64::MAX as u64 - 1;

struct Inner {
    /// Locked in the order it is asked for.
    db: Arc<tokio::sync::Mutex<Connection>>,
    head: watch::Sender<Result<Option<u64>, Error>>,
}

/// This journal's owner lock, taken when it first spawns an agent. Only the journal's handles and
/// their appends hold it, never a background task, so dropping the last handle releases it at
/// once.
struct Owners {
    /// The database's canonical path.
    path: PathBuf,
    /// Which file was there when the journal opened.
    file: FileId,
    held: Mutex<Option<Owner>>,
    /// Agents whose `AgentFinished` could not be appended. This journal no longer holds them, but
    /// `harness_running` may still say so. Changed only while the connection is locked.
    released: Mutex<HashSet<AgentId>>,
    turns: Turns,
}

/// Lets the journals that share a database write in turn. SQLite's write lock goes to whoever asks
/// first once it is free, and a journal with much to write asks at once, so it could keep it from
/// one that looks again only now and then for longer than its `busy_timeout`.
struct Turns {
    /// Locked by the journal that is to have the write lock next, until it has it. This decides
    /// only whose turn it is: the write lock alone keeps writes apart.
    file: File,
    busy_timeout: Duration,
}

/// How long a journal that waits to write sleeps before it looks again.
const LOOK_AGAIN: Duration = Duration::from_millis(1);

impl Turns {
    /// Begin a transaction that holds the write lock, once it is this journal's turn. Fails when
    /// that takes longer than `busy_timeout`.
    fn begin<'a>(&self, db: &'a Connection) -> Result<rusqlite::Transaction<'a>, Error> {
        let started = std::time::Instant::now();
        let mut next = false;
        // Waiting is done here, since SQLite looks again only every 100 ms after a while.
        db.busy_timeout(Duration::ZERO).map_err(error)?;
        let tx = loop {
            next = next
                || match self.file.try_lock() {
                    Ok(()) => true,
                    Err(std::fs::TryLockError::WouldBlock) => false,
                    Err(std::fs::TryLockError::Error(e)) => break Err(error(e)),
                };
            let late = started.elapsed() >= self.busy_timeout;
            if next || late {
                match rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate) {
                    Err(e) if !late && e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {}
                    tx => break tx.map_err(error),
                }
            }
            std::thread::sleep(LOOK_AGAIN);
        };
        if next {
            self.file.unlock().map_err(error)?;
        }
        db.busy_timeout(self.busy_timeout).map_err(error)?;
        tx
    }
}

/// An owner id and the locked file that keeps it alive.
struct Owner {
    id: String,
    file: File,
}

impl Owners {
    /// Begin a transaction as [`Turns::begin`] does, in which no agent in `released` is held.
    fn begin<'a>(&self, db: &'a Connection) -> Result<rusqlite::Transaction<'a>, Error> {
        let tx = self.turns.begin(db)?;
        let me = self.held();
        for agent in &*self.released.lock() {
            tx.execute(
                "DELETE FROM harness_running WHERE agent = ?1 AND owner = ?2",
                params![agent.to_string(), me],
            )
            .map_err(error)?;
        }
        Ok(tx)
    }

    /// Commit `tx`, which [`begin`](Self::begin) began.
    fn commit(&self, tx: rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        tx.commit()?;
        self.released.lock().clear();
        Ok(())
    }

    /// Fails if the database is no longer the file at its path, or that file is empty. SQLite goes
    /// on writing, and nothing written then would be found again: it takes an empty file for a
    /// new database.
    fn check_in_place(&self) -> Result<(), Error> {
        let emptied = std::fs::metadata(&self.path).is_ok_and(|metadata| metadata.len() == 0);
        if !emptied && file_id(&self.path).ok() == Some(self.file) {
            return Ok(());
        }
        Err(error(format!(
            "{}: the database file has been emptied, deleted or replaced; reopen the journal",
            self.path.display()
        )))
    }

    fn owner_file(&self, id: &str) -> PathBuf {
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
        let path = self.owner_file(&id);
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
        let path = self.owner_file(&id.to_string());
        let file = match File::options().write(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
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
    /// `finished`, or one of `finished` that no journal holds has no records or has finished with
    /// no work left.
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
                    return Err(Error::HeldElsewhere(*agent));
                }
                _ => match last_event(tx, *agent)?.as_deref() {
                    None => {
                        return Err(error(format!(
                            "{}: agent {agent} has no records",
                            self.path.display()
                        )));
                    }
                    Some("agent_finished") if is_over(tx, *agent)? => {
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
        if self.held().as_deref() == Some(owner.as_str()) {
            return Err(error(format!(
                "{}: agent {agent} is still running through this journal",
                self.path.display()
            )));
        }
        if self.alive(&owner)? {
            return Err(Error::HeldElsewhere(agent));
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

/// Whether `agent`'s last record in `tx` is the end of a run that has no work left.
fn is_over(tx: &rusqlite::Transaction<'_>, agent: AgentId) -> Result<bool, Error> {
    let last: String = tx
        .query_row(
            "SELECT event FROM harness_records WHERE agent = ?1 ORDER BY seq DESC LIMIT 1",
            [agent.to_string()],
            |r| r.get(0),
        )
        .map_err(error)?;
    let run = LastRun::told_by(&Event::from_json(&last).map_err(error)?);
    Ok(run.is_some_and(|run| !run.has_work_left()))
}

/// Reads the end of the agent's entries in `harness_records_agent`, however many it has.
const NEWEST_SEQ: &str =
    "SELECT seq FROM harness_records WHERE agent = ?1 ORDER BY seq DESC LIMIT 1";

/// The sequence of `agent`'s newest record in `tx`, `None` when it has no records.
fn newest_seq(tx: &rusqlite::Transaction<'_>, agent: AgentId) -> Result<Option<u64>, Error> {
    tx.query_row(NEWEST_SEQ, [agent.to_string()], |r| r.get(0)).optional().map_err(error)
}

impl Drop for Owners {
    fn drop(&mut self) {
        if let Some(owner) = self.held.get_mut().take() {
            // Removed while still locked, so whoever opens it meanwhile finds it gone. A process
            // spawned meanwhile can share the lock a moment past the close, but only on the
            // removed file, which `alive` reads as released.
            #[cfg(unix)]
            let _ = std::fs::remove_file(self.owner_file(&owner.id));
            drop(owner.file);
        }
    }
}

/// Tells a file from every other on Unix; the same for all files elsewhere.
type FileId = (u64, u64);

fn file_id(path: &Path) -> std::io::Result<FileId> {
    let metadata = std::fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Ok((0, 0))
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
            (_, Err(e)) if e.kind() == ErrorKind::NotFound => return Ok(false),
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

/// Runs `f` with the connection where it may block, after every `run` polled before this one. Once
/// polled it runs to its end even if this future is dropped.
async fn run<T: Send + 'static>(
    inner: Arc<Inner>,
    f: impl FnOnce(&Inner, &Connection) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    // The first poll takes this run's place, before the task that waits for its turn starts. In a
    // task that has used up its budget it would be put off, and others could go first.
    let mut turn = Box::pin(inner.db.clone().lock_owned());
    let taken = futures::poll!(tokio::task::unconstrained(&mut turn));
    let blocking = move |db: tokio::sync::OwnedMutexGuard<Connection>| {
        if !db.is_autocommit() {
            return Err(error("connection has an unfinished transaction; reopen the journal"));
        }
        let result = f(&inner, &db);
        if !db.is_autocommit() {
            return Err(error("transaction cleanup failed; reopen the journal"));
        }
        result
    };
    tokio::spawn(async move {
        let db = match taken {
            Poll::Ready(db) => db,
            Poll::Pending => turn.await,
        };
        tokio::task::spawn_blocking(move || blocking(db)).await
    })
    .await
    .map_err(error)?
    .map_err(error)?
}

/// Makes the names of the database's files durable. SQLite syncs the directory too, but ignores it
/// when that fails.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    match File::open(dir)?.sync_all() {
        // The file system does not sync directories.
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => {}
        synced => synced?,
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Puts `db` in WAL mode. Switching a database to it reports a lock another connection holds at
/// once, without waiting for `busy_timeout`, so this waits here.
fn use_wal(db: &Connection, busy_timeout: Duration) -> Result<(), Error> {
    let started = std::time::Instant::now();
    loop {
        let mode = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0));
        match mode {
            Ok(mode) if mode == "wal" => return Ok(()),
            Ok(_) => return Err(error("journal requires a file supporting WAL")),
            Err(e)
                if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && started.elapsed() < busy_timeout =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(error(e)),
        }
    }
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
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let db = Connection::open_with_flags(&path, flags).map_err(error)?;
            // Owner files are found by path, so every way of naming the database, through a link
            // or relative to any directory, must find the same ones.
            let path = std::fs::canonicalize(&path).map_err(error)?;
            db.busy_timeout(busy_timeout).map_err(error)?;
            use_wal(&db, busy_timeout)?;
            db.pragma_update(None, "synchronous", "FULL").map_err(error)?;
            let file = file_id(&path).map_err(error)?;
            let mut turns = path.clone().into_os_string();
            turns.push("-turns");
            let turns = File::options().create(true).truncate(false).write(true).open(turns);
            let turns = Turns { file: turns.map_err(error)?, busy_timeout };
            let tx = turns.begin(&db)?;
            tx.execute_batch(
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
            tx.commit().map_err(error)?;
            sync_dir(path.parent().expect("a file is in a directory")).map_err(error)?;
            let (head, _) = watch::channel(Ok(head_of(&db)?));
            let owners =
                Owners { path, file, held: Mutex::default(), released: Mutex::default(), turns };
            Ok::<_, Error>((
                Arc::new(Inner { db: Arc::new(tokio::sync::Mutex::new(db)), head }),
                Arc::new(owners),
            ))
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
    /// Fails with [`Error::NotJournaled`] when the journal holds nothing for `agent`, with
    /// [`Error::HeldElsewhere`] while another live journal holds the agent (it is running), and
    /// with [`Error::Journal`] while this one does or while it is open (its last record is not
    /// its `AgentFinished`; abandon an orphan with `Harness::abandon` first).
    pub async fn remove_agent(&self, agent: AgentId) -> Result<u64, Error> {
        let owners = self.owners.clone();
        run(self.inner.clone(), move |_, db| {
            let tx = owners.begin(db)?;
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
            owners.commit(tx).map_err(error)?;
            Ok(removed as u64)
        })
        .await
    }

    /// Remove the `MessageAppended`, `AgentInterrupted` and `ContextCheckpoint` records of `agent`
    /// that precede its newest `ContextCheckpoint`: the records that checkpoint supersedes.
    /// Returns how many were removed; 0 when the agent has no checkpoint. Allowed while the agent
    /// runs.
    ///
    /// Every other record is kept, its `AgentSpawned`, `AgentFinished`, `ModelCallCompleted`,
    /// `ModelAttemptDiscarded` and custom events included. A reply that
    /// [`usage`](harness_core::usage) counts from its `MessageAppended`, having no
    /// `ModelCallCompleted`, is kept too, with the record after it, which shows that it has
    /// none: one made elsewhere that [`append_reply`](harness_core::Session::append_reply)
    /// appended, or one journaled before model calls were. So
    /// [`history`](harness_core::history), `last_run`, `usage` and `load_resume` return the same
    /// for the agent before and after, and a policy still reads back what it recorded.
    pub async fn remove_superseded(&self, agent: AgentId) -> Result<u64, Error> {
        let owners = self.owners.clone();
        run(self.inner.clone(), move |_, db| {
            let tx = owners.begin(db)?;
            // `uncompleted`: a reply whose usage is on no `ModelCallCompleted`. A call's is the
            // next record of the agent and has a turn; a sample's has none.
            let removed = tx
                .execute(
                    "WITH records AS (
                        SELECT seq, json_extract(event, '$.event') AS tag,
                            json_extract(event, '$.usage') AS usage,
                            json_extract(event, '$.counted') AS counted,
                            json_extract(event, '$.turn') AS turn
                        FROM harness_records WHERE agent = ?1
                    ), replies AS (
                        SELECT seq, tag, tag = 'message_appended' AND usage IS NOT NULL
                            AND counted IS NOT 1
                            AND NOT (LEAD(tag) OVER by_seq IS 'model_call_completed'
                                AND LEAD(turn) OVER by_seq IS NOT NULL) AS uncompleted
                        FROM records WINDOW by_seq AS (ORDER BY seq)
                    ), superseded AS (
                        SELECT seq, tag, uncompleted
                            OR LAG(uncompleted, 1, 0) OVER (ORDER BY seq) AS counts
                        FROM replies
                    )
                    DELETE FROM harness_records WHERE seq IN (
                        SELECT seq FROM superseded WHERE NOT counts
                        AND tag IN ('message_appended', 'interrupted', 'context_checkpoint')
                        AND seq < (SELECT MAX(seq) FROM harness_records WHERE agent = ?1
                            AND json_extract(event, '$.event') = 'context_checkpoint'))",
                    [agent.to_string()],
                )
                .map_err(error)?;
            owners.commit(tx).map_err(error)?;
            Ok(removed as u64)
        })
        .await
    }

    /// The records with sequences from `from` to the newest committed now, of `agent` or of all.
    fn records(
        &self,
        from: u64,
        agent: Option<AgentId>,
    ) -> BoxStream<'static, Result<Record, Error>> {
        let (inner, path) = (self.inner.clone(), self.owners.path.clone());
        Box::pin(async_stream::try_stream! {
            let upper = run(inner.clone(), |_, db| head_of(db)).await?;
            let mut next = Some(from);
            while let (Some(first), Some(upper)) = (next, upper) && first <= upper {
                let page = run(inner.clone(), move |_, db| {
                    let filter = if agent.is_some() { "agent = ?3" } else { "?3 IS NULL" };
                    let sql = format!(
                        "SELECT seq, ts_millis, event FROM harness_records
                        WHERE seq >= ?1 AND seq <= ?2 AND {filter} ORDER BY seq LIMIT ?4"
                    );
                    rows(db, &sql, params![first, upper, agent.map(|a| a.to_string()), PAGE])
                })
                .await?;
                // Fewer than a page are the last ones.
                next = page.get(PAGE - 1).and_then(|row| row.seq.checked_add(1));
                for record in decode(page, &path).await? {
                    yield record?;
                }
            }
        })
    }
}

/// A row of `harness_records`, not yet decoded.
struct Row {
    seq: u64,
    ts_millis: u64,
    event: String,
}

fn rows(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Row>, Error> {
    let mut query = db.prepare(sql).map_err(error)?;
    let rows = query
        .query_map(params, |row| {
            Ok(Row { seq: row.get(0)?, ts_millis: row.get(1)?, event: row.get(2)? })
        })
        .map_err(error)?;
    rows.collect::<Result<_, _>>().map_err(error)
}

/// The records `rows` hold. One that does not decode is an error naming it, in its place. Takes the
/// database's path and not the journal's `Owners`, which a stream must not keep alive.
async fn decode(rows: Vec<Row>, path: &Path) -> Result<Vec<Result<Record, Error>>, Error> {
    let path = path.to_path_buf();
    let decode = move |Row { seq, ts_millis, event }| match Event::from_json(&event) {
        Ok(event) => Ok(Record { seq, ts_millis, event: Arc::new(event) }),
        Err(e) => Err(error(format!("{}: record {seq}: {e}", path.display()))),
    };
    tokio::task::spawn_blocking(move || rows.into_iter().map(decode).collect()).await.map_err(error)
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

/// The events of one append, checked as far as they can be without the database.
struct Batch {
    /// Each event's agent and JSON.
    events: Vec<(String, String)>,
    spawned: Vec<Spawned>,
}

/// What an `AgentSpawned` claims.
struct Spawned {
    agent: AgentId,
    resumed: bool,
    after: Option<u64>,
}

impl Batch {
    fn of(events: &[Arc<Event>]) -> Result<Self, Error> {
        let mut batch = Self { events: Vec::with_capacity(events.len()), spawned: Vec::new() };
        let mut earlier = HashSet::new();
        for event in events {
            let agent =
                event.agent().ok_or_else(|| error("journal event must belong to an agent"))?;
            if !event.is_durable() {
                return Err(error("journal event must be durable"));
            }
            if let Event::AgentSpawned(event) = &**event {
                if !event.resumed && earlier.contains(&agent) {
                    return Err(Error::AlreadyJournaled(agent));
                }
                if event.after.is_some() && earlier.contains(&agent) {
                    return Err(Error::StaleResume(agent));
                }
                batch.spawned.push(Spawned { agent, resumed: event.resumed, after: event.after });
            }
            earlier.insert(agent);
            batch.events.push((agent.to_string(), event.to_json()?));
        }
        Ok(batch)
    }

    /// Append the events, of which those of `finished` hold an `AgentFinished`, in one transaction.
    /// Returns the last sequence.
    fn append(self, owners: &Owners, db: &Connection, finished: &[AgentId]) -> Result<u64, Error> {
        owners.check_in_place()?;
        let tx = owners.begin(db)?;
        for Spawned { agent, resumed, after } in &self.spawned {
            let newest = newest_seq(&tx, *agent)?;
            if !resumed && newest.is_some() {
                return Err(Error::AlreadyJournaled(*agent));
            }
            if after.is_some() && *after != newest {
                return Err(Error::StaleResume(*agent));
            }
        }
        let spawned: Vec<AgentId> = self.spawned.iter().map(|spawned| spawned.agent).collect();
        owners.update(&tx, &spawned, finished)?;
        let head = insert(&tx, self.events)?;
        owners.commit(tx).map_err(|e| {
            error(format!(
                "{}: commit failed, and opening the journal again may find its events: {e}",
                owners.path.display()
            ))
        })?;
        Ok(head)
    }
}

#[async_trait]
impl Journal for SqliteJournal {
    /// See the [crate docs](crate#what-an-append-guarantees) for what this guarantees.
    ///
    /// Fails with [`Error::Journal`], appending nothing, for an event that is not durable, that
    /// belongs to no agent, or that [`Event::to_json`] refuses, and once the largest sequence
    /// number is taken.
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        let is_finish = |event: &&Arc<Event>| matches!(&***event, Event::AgentFinished(_));
        let finished: Vec<AgentId> =
            events.iter().filter(is_finish).filter_map(|event| event.agent()).collect();
        let batch = Batch::of(events);
        let owners = self.owners.clone();
        run(self.inner.clone(), move |inner, db| {
            let appended = batch.and_then(|batch| batch.append(&owners, db, &finished));
            match appended {
                Ok(head) => publish(inner, Ok(Some(head))),
                Err(_) => owners.released.lock().extend(finished),
            }
            appended.map(drop)
        })
        .await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.load_from(agent, 0)
    }

    fn load_from(
        &self,
        agent: AgentId,
        from_seq: u64,
    ) -> BoxStream<'static, Result<Record, Error>> {
        self.records(from_seq, Some(agent))
    }

    fn load_back(
        &self,
        agent: AgentId,
        before: Option<u64>,
    ) -> BoxStream<'static, Result<Record, Error>> {
        let (inner, path) = (self.inner.clone(), self.owners.path.clone());
        Box::pin(async_stream::try_stream! {
            // No record has a sequence past the column's largest.
            let before = before.and_then(|before| i64::try_from(before).ok());
            let mut last = before.map_or(i64::MAX, |before| before - 1);
            loop {
                // An append made after the first page is above every page that follows.
                let page = run(inner.clone(), move |_, db| {
                    rows(
                        db,
                        "SELECT seq, ts_millis, event FROM harness_records
                        WHERE agent = ?1 AND seq <= ?2 ORDER BY seq DESC LIMIT ?3",
                        params![agent.to_string(), last, PAGE],
                    )
                })
                .await?;
                // Fewer than a page are the first ones.
                let next = page.get(PAGE - 1).map(|row| row.seq as i64 - 1);
                for record in decode(page, &path).await? {
                    yield record?;
                }
                let Some(next) = next else { break };
                last = next;
            }
        })
    }

    fn load_resume(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        let (inner, path) = (self.inner.clone(), self.owners.path.clone());
        Box::pin(async_stream::try_stream! {
            // One statement reads one committed state: the checkpoint it finds cannot be removed
            // before the records after it are read.
            let resume = run(inner, move |_, db| {
                rows(
                    db,
                    "SELECT seq, ts_millis, event FROM harness_records WHERE agent = ?1
                    AND seq >= COALESCE((SELECT MAX(seq) FROM harness_records WHERE agent = ?1
                        AND json_extract(event, '$.event') = 'context_checkpoint'), 0)
                    ORDER BY seq",
                    [agent.to_string()],
                )
            })
            .await?;
            for record in decode(resume, &path).await? {
                yield record?;
            }
        })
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
    let head = head_of(tx)?.unwrap_or(0);
    if head.checked_add(events.len() as u64).is_none_or(|last| last > MAX_SEQ) {
        return Err(error("no sequence numbers are left"));
    }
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
        self.records(from_seq, None)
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
        let owners = self.owners.clone();
        run(self.inner.clone(), move |_, db| {
            let tx = owners.begin(db)?;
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
            owners.commit(tx).map_err(error)?;
            Ok(stored)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::StatementStatus;

    use super::*;

    /// The virtual machine steps `NEWEST_SEQ` takes for an agent with `records` records.
    async fn steps(records: usize) -> i32 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let second = Duration::from_secs(1);
        let journal = SqliteJournal::open(&path, second, second).await.unwrap();
        run(journal.inner.clone(), move |_, db| {
            let agent = AgentId::new().to_string();
            let other = AgentId::new().to_string();
            let tx = db.unchecked_transaction().unwrap();
            for _ in 0..records {
                for agent in [&agent, &other] {
                    tx.execute(
                        "INSERT INTO harness_records(agent, ts_millis, event) VALUES (?1, 0, '{}')",
                        [agent],
                    )
                    .unwrap();
                }
            }
            let mut query = tx.prepare(NEWEST_SEQ).unwrap();
            let newest: u64 = query.query_row([&agent], |r| r.get(0)).unwrap();
            assert_eq!(newest, 2 * records as u64 - 1);
            Ok(query.get_status(StatementStatus::VmStep))
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn finding_an_agents_newest_record_takes_no_longer_with_more_records() {
        assert_eq!(steps(2).await, steps(2000).await);
    }
}
