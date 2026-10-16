//! A durable harness-core journal in one JSONL file, held by one process at a time.
//!
//! A [`Journal`] that appends one JSON [`Record`] per line to a file.
//!
//! Every append is flushed and `fsync`ed before it returns, and completes even if its caller stops
//! waiting. Opening the journal scans the file once to recover the next sequence number and an
//! index of each agent's records, so [`Journal::load`] reads only that agent's lines. A final line
//! without a newline is an append that never returned (the process died mid-write); opening
//! truncates it. Records are never removed; `harness-journal-sqlite` can remove them.
//!
//! An open journal holds an exclusive advisory lock on its file, so no other `JsonlJournal`, in
//! this process or another, can append to it at the same time. On macOS, a process spawned while
//! the journal is closing its file can briefly share the lock, so reopening the file in that
//! moment can be refused.
//!
//! A new agent's `AgentSpawned` fails with [`Error::AlreadyJournaled`] when the file already holds
//! a record of that agent. Only one process can open the file, so this does not let several live
//! processes claim ids; use the SQLite journal for that.

use std::collections::HashMap;
use std::io::SeekFrom;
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
use serde::Deserialize;
use tokio::fs::File;
use tokio::fs::OpenOptions;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::sync::Mutex;
use tokio::sync::OwnedMutexGuard;

/// A [`Journal`] backed by one JSON-lines file.
pub struct JsonlJournal {
    path: PathBuf,
    state: Arc<Mutex<State>>,
}

struct State {
    file: File,
    /// Length of the file's acknowledged content; the write position.
    len: u64,
    next_seq: u64,
    lines: HashMap<AgentId, Vec<Line>>,
    /// Set when a failed append could not be rolled back, leaving the file's tail unknown.
    poisoned: bool,
}

/// Byte range of one record, excluding its newline.
#[derive(Clone, Copy)]
struct Line {
    offset: u64,
    len: usize,
}

/// The fields of a record the index needs, read without decoding the event.
#[derive(Deserialize)]
struct Header {
    seq: u64,
    event: EventHeader,
}

#[derive(Deserialize)]
struct EventHeader {
    agent: AgentId,
}

impl JsonlJournal {
    /// Open the journal at `path`, creating it and its parent directories if needed. The file
    /// stays locked until the journal is dropped.
    ///
    /// Fails if another journal holds the file open, a complete line is not a record, or sequence
    /// numbers do not increase.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .await?
            .into_std()
            .await;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(Error::Journal(format!(
                    "{}: journal is still open, in this process or another",
                    path.display()
                )));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let mut file = File::from_std(file);

        let mut lines: HashMap<AgentId, Vec<Line>> = HashMap::new();
        let mut next_seq = 0;
        let mut len = 0u64;
        let mut torn = false;
        {
            let mut reader = BufReader::new(&mut file);
            let mut buf = Vec::new();
            let mut line_no = 0usize;
            loop {
                buf.clear();
                let read = reader.read_until(b'\n', &mut buf).await?;
                if read == 0 {
                    break;
                }
                line_no += 1;
                if buf.last() != Some(&b'\n') {
                    torn = true;
                    break;
                }
                let body = &buf[..buf.len() - 1];
                let header: Header = serde_json::from_slice(body).map_err(|e| {
                    Error::Journal(format!("{}: line {line_no}: {e}", path.display()))
                })?;
                if header.seq < next_seq {
                    return Err(Error::Journal(format!(
                        "{}: line {line_no}: sequence number {} after {}",
                        path.display(),
                        header.seq,
                        next_seq - 1
                    )));
                }
                next_seq = header.seq + 1;
                lines
                    .entry(header.event.agent)
                    .or_default()
                    .push(Line { offset: len, len: body.len() });
                len += read as u64;
            }
        }
        if torn {
            file.set_len(len).await?;
            file.sync_data().await?;
        }
        file.seek(SeekFrom::Start(len)).await?;

        Ok(Self {
            path,
            state: Arc::new(Mutex::new(State { file, len, next_seq, lines, poisoned: false })),
        })
    }
}

#[async_trait]
impl Journal for JsonlJournal {
    /// Fails with [`Error::Journal`], appending nothing, for an event that is not durable or that
    /// belongs to no agent.
    ///
    /// Cancel-safe: once the journal's lock is acquired, the write, `fsync`, and index update run
    /// to completion on their own task even if this future is dropped.
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        if events.is_empty() {
            return Ok(());
        }
        let events = events
            .iter()
            .map(|event| {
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
                Ok((agent, event.clone()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let state = self.state.clone().lock_owned().await;
        let path = self.path.clone();
        tokio::spawn(append_locked(state, path, events))
            .await
            .map_err(|e| Error::Journal(format!("{}: append failed: {e}", self.path.display())))?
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
        let path = self.path.clone();
        let state = Arc::downgrade(&self.state);
        Box::pin(async_stream::try_stream! {
            let state = open_state(&state, &path)?;
            let lines = state.lock().await.lines.get(&agent).cloned().unwrap_or_default();
            drop(state);
            if lines.is_empty() {
                return;
            }
            let mut file = File::open(&path).await?;
            let mut buf = Vec::new();
            for line in lines {
                buf.resize(line.len, 0);
                file.seek(SeekFrom::Start(line.offset)).await?;
                file.read_exact(&mut buf).await?;
                let record: Record = serde_json::from_slice(&buf).map_err(|e| {
                    Error::Journal(format!("{}: record at byte {}: {e}", path.display(), line.offset))
                })?;
                yield record;
            }
        })
    }
}

/// The journal's state, unless the journal has been dropped. Streams hold the state weakly, so
/// that an unfinished stream does not keep the file locked.
fn open_state(state: &Weak<Mutex<State>>, path: &Path) -> Result<Arc<Mutex<State>>, Error> {
    state.upgrade().ok_or_else(|| Error::Journal(format!("{}: journal closed", path.display())))
}

async fn append_locked(
    mut state: OwnedMutexGuard<State>,
    path: PathBuf,
    events: Vec<(AgentId, Arc<Event>)>,
) -> Result<(), Error> {
    if state.poisoned {
        return Err(Error::Journal(format!(
            "{}: a failed append left the file in an unknown state; reopen the journal",
            path.display()
        )));
    }

    for (agent, event) in &events {
        if matches!(&**event, Event::AgentSpawned(e) if !e.resumed)
            && state.lines.contains_key(agent)
        {
            return Err(Error::AlreadyJournaled(*agent));
        }
    }

    let ts_millis = now_millis();
    let mut buf = Vec::new();
    let mut appended = Vec::with_capacity(events.len());
    for (seq, (agent, event)) in (state.next_seq..).zip(&events) {
        let record = Record { seq, ts_millis, event: event.clone() };
        let start = buf.len();
        serde_json::to_writer(&mut buf, &record)?;
        appended.push((*agent, Line { offset: state.len + start as u64, len: buf.len() - start }));
        buf.push(b'\n');
    }

    if let Err(e) = write_durably(&mut state.file, &buf).await {
        let len = state.len;
        if rollback(&mut state.file, len).await.is_err() {
            state.poisoned = true;
        }
        return Err(e.into());
    }

    state.len += buf.len() as u64;
    state.next_seq += events.len() as u64;
    for (agent, line) in appended {
        state.lines.entry(agent).or_default().push(line);
    }
    Ok(())
}

async fn write_durably(file: &mut File, buf: &[u8]) -> std::io::Result<()> {
    file.write_all(buf).await?;
    file.flush().await?;
    file.sync_data().await
}

async fn rollback(file: &mut File, len: u64) -> std::io::Result<()> {
    file.set_len(len).await?;
    file.seek(SeekFrom::Start(len)).await?;
    Ok(())
}
