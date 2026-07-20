use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::Error;
use harness_core::id::AgentId;
use harness_core::journal::Journal;
use harness_core::journal::Record;
use serde_json::Value;
use tokio::fs::File as TokioFile;
use tokio::fs::OpenOptions;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

/// Default tail-first scan window. The last 64 KiB is read on the
/// happy path; anything older pays the full scan.
const TAIL_SCAN_BYTES: u64 = 64 * 1024;

pub struct JsonlJournal {
    path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl JsonlJournal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), write_lock: Arc::new(Mutex::new(())) }
    }

    async fn open_writer(&self) -> std::io::Result<TokioFile> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
    }
}

#[async_trait]
impl Journal for JsonlJournal {
    async fn append(&self, record: &Record) -> Result<(), Error> {
        let _guard = self.write_lock.lock().await;
        let mut writer = self.open_writer().await?;
        let line = serialize_record(record)?;
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok(())
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        let path = self.path.clone();
        let agent_filter = agent;
        Box::pin(async_stream::stream! {
            let file = match TokioFile::open(&path).await {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => { yield Err(Error::Io(e)); return; }
            };
            let reader = tokio::io::BufReader::new(file);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.is_empty() { continue; }
                match deserialize_record(&line) {
                    Ok(rec) => if rec.agent == agent_filter { yield Ok(rec); },
                    Err(e) => yield Err(e),
                }
            }
        })
    }

    async fn snapshot(&self, agent: AgentId, history_json: Value) -> Result<(), Error> {
        let snap_path = self.path.with_extension("snapshot.json");
        if let Some(parent) = snap_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let body = serde_json::json!({
            "agent": agent,
            "history": history_json,
        });
        let s = serde_json::to_string(&body)?;
        tokio::fs::write(snap_path, s).await?;
        Ok(())
    }

    fn max_seq(&self) -> Result<Option<u64>, Error> {
        // Rehydration read is one-shot startup work, so a blocking
        // lock is acceptable here. We never map lock contention to
        // `Ok(None)` ("empty journal") because that would silently
        // reset the bus's sequence counter to `0` and re-allocate
        // sequence numbers that the on-disk journal already
        // distributed — exactly the duplicate-seq defect this method
        // exists to prevent.
        //
        // We use `spawn_blocking` when called inside a tokio runtime
        // so the read runs on a blocking-safe thread; the
        // `tokio::sync::Mutex::blocking_lock` would otherwise panic
        // with "Cannot block the current thread from within a
        // runtime" under the multi-thread test flavor.
        let path = self.path.clone();
        let lock = self.write_lock.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let join = handle.spawn_blocking(move || {
                    let _guard = lock.blocking_lock();
                    scan_max_seq_sync(&path)
                });
                futures::executor::block_on(join).unwrap_or_else(|e| {
                    Err(Error::Io(std::io::Error::other(format!("join error: {e}"))))
                })
            }
            Err(_) => {
                let _guard = self.write_lock.blocking_lock();
                scan_max_seq_sync(&self.path)
            }
        }
    }
}

/// Synchronous tail-first scan of the JSONL file. Reads the last
/// [`TAIL_SCAN_BYTES`] bytes of the file looking for records; falls
/// back to a full scan when the tail is empty or when no parseable
/// record is found in the tail.
///
/// The tail read discards any bytes preceding the first `\n` so a
/// partial first line is never fed to [`scan_lines_for_max_seq`]
/// (which would otherwise misparse the leftover fragment and
/// surface a confusing decode error).
fn scan_max_seq_sync(path: &std::path::Path) -> Result<Option<u64>, Error> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    let metadata = file.metadata()?;
    let size = metadata.len();
    if size == 0 {
        return Ok(None);
    }

    // Tail-first pass: read up to the last TAIL_SCAN_BYTES bytes.
    let tail_offset = size.saturating_sub(TAIL_SCAN_BYTES);
    let tail_len = size - tail_offset;
    let mut tail_buf = vec![0u8; tail_len as usize];
    file.seek(SeekFrom::Start(tail_offset))?;
    file.read_exact(&mut tail_buf)?;

    // Drop any leading bytes that precede the first newline: the
    // tail window may have started mid-line, and feeding a partial
    // first line to the JSON parser would surface a confusing
    // "expected ident" error before the full-scan fallback could
    // rescue the call. If the tail contains no newline at all the
    // window holds a single partial line; skip the tail pass and
    // rely on the full-scan fallback.
    let aligned_tail = match tail_buf.iter().position(|&b| b == b'\n') {
        Some(idx) => &tail_buf[idx + 1..],
        None => &[][..],
    };

    if !aligned_tail.is_empty() {
        if let Some(seq) = scan_lines_for_max_seq(aligned_tail)? {
            return Ok(Some(seq));
        }
    }

    // Full-scan fallback: read every line from byte 0. If the tail did
    // not contain any parseable records (e.g. the file is smaller than
    // TAIL_SCAN_BYTES but contains records earlier, or the tail bytes
    // happened to land mid-record), we re-read the whole file.
    file.seek(SeekFrom::Start(0))?;
    let mut full_buf = Vec::with_capacity(size as usize);
    file.read_to_end(&mut full_buf)?;
    let seq = scan_lines_for_max_seq(&full_buf)?;
    Ok(seq)
}

/// Scan a byte buffer line-by-line and return the maximum `seq` found
/// across all parseable records. A decode failure mid-scan propagates
/// as `Err` — silent fallback to `Ok(None)` would silently degrade to
/// `seq: 0` on the next rehydration, which is exactly the bug this
/// method is meant to prevent.
fn scan_lines_for_max_seq(buf: &[u8]) -> Result<Option<u64>, Error> {
    let reader = BufReader::new(buf);
    let mut max: Option<u64> = None;
    for line in reader.lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let rec = deserialize_record(&line)?;
        max = Some(max.map_or(rec.seq, |m| m.max(rec.seq)));
    }
    Ok(max)
}

fn serialize_record(record: &Record) -> Result<String, Error> {
    Ok(serde_json::to_string(record)?)
}

fn deserialize_record(line: &str) -> Result<Record, Error> {
    match serde_json::from_str::<Record>(line) {
        Ok(rec) => Ok(rec),
        Err(_) => {
            // Unknown fallback so the journal remains loadable when an event tag
            // no longer has a registered implementation.
            let v: Value = serde_json::from_str(line)?;
            let agent: AgentId =
                serde_json::from_value(v.get("agent").cloned().unwrap_or(Value::Null))?;
            let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
            let ts_millis = v.get("ts_millis").and_then(|x| x.as_u64()).unwrap_or(0);
            let event_data = v.get("event").cloned().unwrap_or(Value::Null);
            let boxed: Box<dyn harness_core::event::Event> =
                harness_core::journal::unknown_from(event_data, agent);
            let event: std::sync::Arc<dyn harness_core::event::Event> = std::sync::Arc::from(boxed);
            Ok(Record { seq, ts_millis, agent, event })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_core::event::AgentFinished;
    use std::sync::Arc as StdArc;

    fn make_record(seq: u64, agent: harness_core::id::AgentId) -> Record {
        Record {
            seq,
            ts_millis: seq * 10,
            agent,
            event: StdArc::new(AgentFinished { agent, error: None })
                as StdArc<dyn harness_core::event::Event>,
        }
    }

    fn tempdir() -> std::path::PathBuf {
        let base = std::env::temp_dir();
        let unique = format!("harness-journal-max-seq-{}", std::process::id());
        let p = base.join(unique);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn max_seq_returns_none_for_missing_file() {
        // File does not exist — `max_seq` must return `Ok(None)`
        // rather than an error, so a fresh harness can be built
        // against a non-existent journal path.
        let dir = tempdir();
        let path = dir.join("missing.jsonl");
        let journal = JsonlJournal::new(&path);
        let result = journal.max_seq();
        assert_eq!(result.unwrap(), None);
    }

    #[test]
    fn max_seq_returns_none_for_empty_file() {
        let dir = tempdir();
        let path = dir.join("empty.jsonl");
        std::fs::write(&path, "").unwrap();
        let journal = JsonlJournal::new(&path);
        let result = journal.max_seq();
        assert_eq!(result.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn max_seq_reads_tail_then_falls_back_to_full_scan() {
        // The journal has 200 records with seqs 0..=199. The last
        // 64 KiB tail must contain some of them; the function must
        // return the maximum seq it sees.
        let dir = tempdir();
        let path = dir.join("with_records.jsonl");
        let journal = StdArc::new(JsonlJournal::new(&path));
        let agent = harness_core::id::AgentId::alloc();
        for seq in 0..200u64 {
            journal.append(&make_record(seq, agent)).await.unwrap();
        }
        let result = journal.max_seq();
        let max = result.expect("max_seq must succeed on a healthy journal");
        assert_eq!(max, Some(199), "max_seq must return the highest seq on disk");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn max_seq_propagates_decode_error_mid_scan() {
        // A line that is not parseable as a Record must propagate as
        // an `Err`. The design calls out: silent fallback to `Ok(None)`
        // would silently degrade to `seq: 0` on the next
        // rehydration, which is exactly the bug this method is meant
        // to prevent.
        let dir = tempdir();
        let path = dir.join("corrupt.jsonl");
        // First write a valid record.
        let journal = StdArc::new(JsonlJournal::new(&path));
        let agent = harness_core::id::AgentId::alloc();
        journal.append(&make_record(7, agent)).await.unwrap();
        // Append a corrupt line. `deserialize_record` only falls back
        // when the JSON parses; it fails when the JSON itself is
        // invalid.
        let mut raw = std::fs::read_to_string(&path).unwrap();
        raw.push_str("this is not json\n");
        std::fs::write(&path, raw).unwrap();

        let result = journal.max_seq();
        assert!(
            result.is_err(),
            "max_seq must propagate decode errors, not silently return Ok(None): {result:?}",
        );
    }
}
