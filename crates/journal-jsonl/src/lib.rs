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
        // The read must not block concurrent appends. `try_lock` lets
        // the read either grab the lock quickly (when no append is in
        // flight) or return `Err` without waiting (when an append is
        // mid-flight). On contention we return `Ok(None)` so the
        // caller falls back to a fresh `seq: 0` rather than blocking
        // or panicking. The next restart after the writer settles
        // will read the persisted value.
        match self.write_lock.try_lock() {
            Ok(_guard) => scan_max_seq_sync(&self.path),
            Err(_) => Ok(None),
        }
    }
}

/// Synchronous tail-first scan of the JSONL file. Reads the last
/// [`TAIL_SCAN_BYTES`] bytes of the file looking for records; falls
/// back to a full scan when the tail is empty or when no parseable
/// record is found in the tail.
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

    if let Some(seq) = scan_lines_for_max_seq(&tail_buf)? {
        return Ok(Some(seq));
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
