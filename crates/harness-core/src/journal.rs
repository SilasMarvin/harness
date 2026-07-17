use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::Deserialize;
use serde::Serialize;

use crate::Error;
use crate::content::Message;
use crate::event::MessageAppended;
use crate::event::Unknown;
use crate::id::AgentId;

#[derive(Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    pub ts_millis: u64,
    pub agent: AgentId,
    #[serde(with = "event_serde")]
    pub event: Arc<dyn crate::event::Event>,
}

mod event_serde {
    use std::sync::Arc;

    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serialize;
    use serde::Serializer;

    use crate::event::Event;

    pub fn serialize<S: Serializer>(ev: &Arc<dyn Event>, ser: S) -> Result<S::Ok, S::Error> {
        let trait_obj: &dyn Event = ev.as_ref();
        trait_obj.serialize(ser)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Arc<dyn Event>, D::Error> {
        let boxed: Box<dyn Event> = Box::deserialize(de)?;
        Ok(Arc::from(boxed))
    }
}

#[async_trait]
pub trait Journal: Send + Sync {
    async fn append(&self, record: &Record) -> Result<(), Error>;
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>>;
    async fn snapshot(&self, agent: AgentId, history_json: serde_json::Value) -> Result<(), Error> {
        let _ = (agent, history_json);
        Ok(())
    }

    /// Maximum `Record::seq` value persisted across all agents, used by
    /// `HarnessBuilder::try_build` to rehydrate the bus's sequence
    /// counter so restart-stable `Record::seq` values survive a process
    /// restart. The default impl returns `Ok(None)` so journals that
    /// cannot cheaply answer (in-memory caches, write-only sinks, etc.)
    /// opt out cleanly. File-backed journals should override and
    /// implement a tail-first scan.
    fn max_seq(&self) -> Result<Option<u64>, Error> {
        Ok(None)
    }
}

pub fn project(records: impl IntoIterator<Item = Record>) -> Vec<Arc<Message>> {
    let mut out = Vec::new();
    for r in records {
        if let Some(ma) = r.event.as_any().downcast_ref::<MessageAppended>() {
            out.push(ma.message.clone());
        }
    }
    out
}

pub fn unknown_from(data: serde_json::Value, agent: AgentId) -> Box<dyn crate::event::Event> {
    let tag = data.get("event").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
    Box::new(Unknown { agent, tag, data })
}

/// A no-op journal. The runtime uses this by default if no other journal is supplied.
pub struct NoopJournal;

#[async_trait]
impl Journal for NoopJournal {
    async fn append(&self, _record: &Record) -> Result<(), Error> {
        Ok(())
    }
    fn load(&self, _agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        Box::pin(futures::stream::empty())
    }
    // Inherits the default `max_seq` returning `Ok(None)`: a no-op
    // journal has no persisted state to rehydrate from.
}
