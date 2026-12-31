//! A durable harness-core journal in one JSONL file, held by one process at a time.
//!
//! A [`Journal`] that appends one JSON [`Record`] per line to a file.
//!
//! # What an append guarantees
//!
//! - **`Ok` means durable.** The events are written and `fsync`ed first, and the names of the file
//!   and of the directories it is in are synced when a file with no content is opened. This is as
//!   strong as the file system's and the device's own promise to have stored what they synced.
//! - **All or nothing.** The records of an append of several events each say `"batch":[i,n]`,
//!   record `i` of `n`. If the process or the machine stops during an append, the next open finds
//!   either all of its events or none of them.
//! - **Failure keeps nothing.** A failed append cuts the file back. If that fails too, the error
//!   says so: the events stay invisible, and the next append retries the cut before it writes, but
//!   opening the file again before then may find all of them.
//! - **Cancel-safe.** Dropping an append's future while it waits for earlier appends keeps nothing;
//!   after that the append completes.
//!
//! An append refuses an event [`Event::to_json`] refuses, so what is written loads again. It fails
//! rather than write to a file that has been deleted (where the platform tells) or whose length
//! another program changed. Records are never removed; `harness-journal-sqlite` can remove them.
//!
//! # Opening
//!
//! Opening reads the file once to recover the next sequence number and an index of each agent's
//! records, so [`Journal::load`] reads only that agent's lines, and [`Journal::load_from`] and
//! [`Journal::load_back`] only those they yield. It never changes a file that exists. What an
//! append that never returned left at the end is ignored, and the next append removes it.
//!
//! Only damage a crash can leave is ignored: a last append cut short, or holding a hole that reads
//! as zeros. A file that is not a journal, a line that is not a record, and damage that a later
//! append follows all fail the open. So does a file that starts with such a hole, unless it is of
//! whole 4 KiB pages and a record of the same append follows it: nothing else shows that the file
//! is a journal. Its error says that it holds no acknowledged record. Damage inside a line that is
//! still JSON is not detected, or only when its record is loaded: records carry no checksum.
//!
//! # One journal at a time
//!
//! An open journal holds an exclusive advisory lock on its file, so no other `JsonlJournal`, in
//! this process or another, can open it, by any path or link. The operating system releases a
//! crashed process's lock. Opening fails where file locks are not supported. Other programs can
//! read the file at any time, and may see an append before it is durable.
//!
//! An open journal keeps using the file it opened, whatever happens to the path or the working
//! directory.
//!
//! A new agent's `AgentSpawned` fails with [`Error::AlreadyJournaled`] when the file already holds
//! a record of that agent, and a resume's fails with [`Error::StaleResume`] when the agent has a
//! newer record than the resume read. Only one process can open the file, so this does not let
//! several live processes claim ids; use the SQLite journal for that. For the same reason give an
//! open journal to one [`Harness`](harness_core::Harness) at a time: two that share it can both
//! resume an agent.

mod recover;
mod storage;

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Record;
use harness_core::now_millis;
use tokio::sync::Mutex;

use crate::recover::Line;
use crate::recover::Recovered;
use crate::recover::recover;
use crate::storage::Storage;

/// A [`Journal`] backed by one JSON-lines file.
pub struct JsonlJournal {
    /// The path the journal was opened with, for errors only.
    path: PathBuf,
    state: Arc<Mutex<State>>,
}

struct State {
    storage: Arc<Storage>,
    /// Length of the file's acknowledged content; the write position.
    len: u64,
    /// Whether the file may hold anything after `len`, left by an append that did not finish.
    torn: bool,
    /// Whether the last acknowledged record has no newline.
    unterminated: bool,
    /// `None` once the largest sequence number is taken.
    next_seq: Option<u64>,
    lines: HashMap<AgentId, Vec<Line>>,
}

/// Releases the file at once, unless an append whose future was dropped is still running: then
/// that append does, as it ends. Appends and streams can own the state or its file a moment longer
/// than they use it, so the lock does not wait for the last of them.
impl Drop for JsonlJournal {
    fn drop(&mut self) {
        if let Ok(state) = self.state.try_lock() {
            state.storage.unlock();
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.storage.unlock();
    }
}

impl JsonlJournal {
    /// Open the journal at `path`, creating it and its parent directories if needed. The file
    /// stays locked until the journal is dropped.
    ///
    /// Fails, leaving the file as it was, if another journal holds it open, it is not a regular
    /// file, a line is not a record, or sequence numbers do not increase; see the
    /// [crate docs](crate#opening) for the damage it reads past.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        let opening = path.clone();
        let state = blocking(&path, move || {
            let in_file = |e| Error::Journal(format!("{}: {e}", opening.display()));
            let storage = Storage::open(&opening).map_err(in_file)?.ok_or_else(|| {
                Error::Journal(format!(
                    "{}: journal is still open, in this process or another",
                    opening.display()
                ))
            })?;
            let Recovered { len, torn, unterminated, next_seq, lines } =
                recover(storage.file(), &opening)?;
            let storage = Arc::new(storage);
            Ok(State { storage, len, torn, unterminated, next_seq, lines })
        })
        .await?;
        Ok(Self { path, state: Arc::new(Mutex::new(state)) })
    }
}

#[async_trait]
impl Journal for JsonlJournal {
    /// See the [crate docs](crate#what-an-append-guarantees) for what this guarantees.
    ///
    /// Fails with [`Error::Journal`], appending nothing, for an event that is not durable, that
    /// belongs to no agent, or that [`Event::to_json`] refuses, and once the largest sequence
    /// number is taken.
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        let mut encoded = Vec::with_capacity(events.len());
        for event in events {
            let refuse = |why: &str| {
                Error::Journal(format!(
                    "{}: `{}` {why} and cannot be journaled",
                    self.path.display(),
                    event.tag()
                ))
            };
            let agent = event.agent().ok_or_else(|| refuse("belongs to no agent"))?;
            if !event.is_durable() {
                return Err(refuse("is not durable"));
            }
            let (starts, after) = match &**event {
                Event::AgentSpawned(spawned) => (!spawned.resumed, spawned.after),
                _ => (false, None),
            };
            encoded.push(Encoded { agent, starts, after, json: event.to_json()? });
        }
        let mut state = self.state.clone().lock_owned().await;
        let path = self.path.clone();
        blocking(&self.path, move || state.append(&path, &encoded)).await
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>> {
        let (state, path) = (Arc::downgrade(&self.state), self.path.clone());
        Box::pin(async_stream::try_stream! {
            let mut agents: Vec<(u64, AgentId)> = open_state(&state, &path)?
                .lock()
                .await
                .lines
                .iter()
                .map(|(agent, lines)| (lines[0].offset, *agent))
                .collect();
            agents.sort();
            for (_, agent) in agents {
                yield agent;
            }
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
        self.records(agent, move |lines| {
            let first = lines.partition_point(|line| line.seq < from_seq);
            lines[first..].to_vec()
        })
    }

    fn load_back(
        &self,
        agent: AgentId,
        before: Option<u64>,
    ) -> BoxStream<'static, Result<Record, Error>> {
        self.records(agent, move |lines| {
            let below = |line: &Line| before.is_none_or(|before| line.seq < before);
            let end = lines.partition_point(below);
            lines[..end].iter().rev().copied().collect()
        })
    }
}

impl JsonlJournal {
    /// The records of the lines `choose` returns, given those of `agent` when the stream is first
    /// read.
    fn records(
        &self,
        agent: AgentId,
        choose: impl FnOnce(&[Line]) -> Vec<Line> + Send + 'static,
    ) -> BoxStream<'static, Result<Record, Error>> {
        let path = self.path.clone();
        let state = Arc::downgrade(&self.state);
        Box::pin(async_stream::try_stream! {
            let (storage, lines) = {
                let state = open_state(&state, &path)?;
                let state = state.lock().await;
                let lines = state.lines.get(&agent).map_or(&[][..], Vec::as_slice);
                (state.storage.clone(), choose(lines))
            };
            for page in pages(&lines) {
                let (storage, page, file) = (storage.clone(), page.to_vec(), path.clone());
                let read = move || {
                    Ok(page.iter().map(|line| read(&storage, &file, agent, *line)).collect())
                };
                let records: Vec<Result<Record, Error>> = blocking(&path, read).await?;
                for record in records {
                    yield record?;
                }
            }
        })
    }
}

/// An event to append, as the JSON to store.
struct Encoded {
    agent: AgentId,
    /// Whether it starts a new agent.
    starts: bool,
    /// For a resume, the sequence that must be the agent's newest.
    after: Option<u64>,
    json: String,
}

impl State {
    fn append(&mut self, path: &Path, events: &[Encoded]) -> Result<(), Error> {
        let fail = |why: String| Error::Journal(format!("{}: {why}", path.display()));
        let mut earlier = HashSet::new();
        for Encoded { agent, starts, after, .. } in events {
            let first = earlier.insert(*agent);
            let newest = self.lines.get(agent).and_then(|lines| lines.last()).map(|line| line.seq);
            if *starts && (newest.is_some() || !first) {
                return Err(Error::AlreadyJournaled(*agent));
            }
            if after.is_some() && (*after != newest || !first) {
                return Err(Error::StaleResume(*agent));
            }
        }
        let size = events.len() as u64;
        let (first_seq, last_seq) = self
            .next_seq
            .and_then(|first| Some((first, first.checked_add(size - 1)?)))
            .ok_or_else(|| fail("no sequence numbers are left".into()))?;

        self.prepare().map_err(|e| fail(format!("nothing was appended: {e}")))?;

        let ts_millis = now_millis();
        let mut buf = String::new();
        if self.unterminated {
            buf.push('\n');
        }
        let mut lines = Vec::with_capacity(events.len());
        for (seq, Encoded { agent, json, .. }) in (first_seq..=last_seq).zip(events) {
            let start = buf.len();
            let _ = write!(buf, "{{\"seq\":{seq},\"ts_millis\":{ts_millis},");
            if size > 1 {
                let _ = write!(buf, "\"batch\":[{},{size}],", seq - first_seq + 1);
            }
            let _ = write!(buf, "\"event\":{json}}}");
            let line = Line { seq, offset: self.len + start as u64, len: buf.len() - start };
            lines.push((*agent, line));
            buf.push('\n');
        }

        self.torn = true;
        let written = self.storage.write_all_at(buf.as_bytes(), self.len);
        if let Err(e) = written.and_then(|()| self.storage.sync()) {
            return Err(match self.cut() {
                Ok(()) => fail(format!("nothing was appended: {e}")),
                Err(cut) => fail(format!(
                    "append failed: {e}; removing it failed too, so opening the file again may \
                     find its events: {cut}"
                )),
            });
        }
        self.torn = false;
        self.unterminated = false;
        self.len += buf.len() as u64;
        self.next_seq = last_seq.checked_add(1);
        for (agent, line) in lines {
            self.lines.entry(agent).or_default().push(line);
        }
        Ok(())
    }

    /// Checks that the file is still the one this journal wrote, and removes what an append that
    /// did not finish left at its end.
    fn prepare(&mut self) -> std::io::Result<()> {
        if self.storage.is_deleted()? {
            return Err(std::io::Error::other("the file has been deleted"));
        }
        let len = self.storage.len()?;
        if len < self.len || (len > self.len && !self.torn) {
            return Err(std::io::Error::other(format!(
                "another program changed the file: it is {len} bytes long, not {}; reopen the \
                 journal",
                self.len
            )));
        }
        if self.torn { self.cut() } else { Ok(()) }
    }

    /// Cuts the file back to its acknowledged content. Durable before anything is written there
    /// again, so that a crash cannot leave a new append joined to the end of an old one.
    fn cut(&mut self) -> std::io::Result<()> {
        self.storage.truncate(self.len)?;
        self.torn = false;
        Ok(())
    }
}

/// `lines` in runs to read at once: at most 64 records, and more than one only up to 1 MiB.
fn pages(mut lines: &[Line]) -> impl Iterator<Item = &[Line]> {
    std::iter::from_fn(move || {
        let mut bytes = 0;
        let fits = lines.iter().take(64).take_while(|line| {
            bytes += line.len;
            bytes <= 1 << 20
        });
        let (page, rest) = lines.split_at(fits.count().max(1).min(lines.len()));
        lines = rest;
        (!page.is_empty()).then_some(page)
    })
}

fn read(storage: &Storage, path: &Path, agent: AgentId, line: Line) -> Result<Record, Error> {
    let fail = |why: String| {
        Error::Journal(format!("{}: record at byte {}: {why}", path.display(), line.offset))
    };
    let mut buf = vec![0; line.len];
    storage.read_exact_at(&mut buf, line.offset).map_err(|e| fail(e.to_string()))?;
    let json = std::str::from_utf8(&buf).map_err(|e| fail(e.to_string()))?;
    let record = Record::from_json(json).map_err(|e| fail(e.to_string()))?;
    if record.event.agent() != Some(agent) {
        return Err(fail(format!("another program changed it: it is not agent {agent}'s")));
    }
    Ok(record)
}

/// The journal's state, unless the journal has been dropped. Streams hold the state weakly, so
/// that an unfinished stream does not keep the file locked.
fn open_state(state: &Weak<Mutex<State>>, path: &Path) -> Result<Arc<Mutex<State>>, Error> {
    state.upgrade().ok_or_else(|| Error::Journal(format!("{}: journal closed", path.display())))
}

/// Runs `f` where it may block. It runs to its end even if this future is dropped.
async fn blocking<T: Send + 'static>(
    path: &Path,
    f: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let done = tokio::task::spawn_blocking(f).await;
    done.map_err(|e| Error::Journal(format!("{}: {e}", path.display())))?
}

#[cfg(all(test, unix))]
mod tests;
