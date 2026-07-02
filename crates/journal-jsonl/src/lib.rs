use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::Error;
use harness_core::id::AgentId;
use harness_core::journal::Journal;
use harness_core::journal::Record;
use serde_json::Value;
use tokio::fs::File;
use tokio::fs::OpenOptions;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::sync::Mutex;

pub struct JsonlJournal {
    path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl JsonlJournal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), write_lock: Arc::new(Mutex::new(())) }
    }

    async fn open_writer(&self) -> std::io::Result<File> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        OpenOptions::new().create(true).append(true).open(&self.path).await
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
            let file = match File::open(&path).await {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => { yield Err(Error::Io(e)); return; }
            };
            let reader = BufReader::new(file);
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
