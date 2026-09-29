use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as _;

use crate::Error;
use crate::content::Message;
use crate::event::Event;
use crate::event::MessageAppended;
use crate::event::Unknown;
use crate::id::AgentId;

/// One journaled event. The journal assigns `seq` and `ts_millis` when it appends the event.
///
/// Deserializing is strict: a record whose event tag is not registered loads as [`Unknown`], and
/// any other malformed record is an error.
#[derive(Debug, Serialize)]
pub struct Record {
    /// Position in the journal; increases monotonically.
    pub seq: u64,
    /// When the event was appended, from [`now_millis`].
    pub ts_millis: u64,
    /// The event.
    #[serde(serialize_with = "serialize_event")]
    pub event: Arc<dyn Event>,
}

fn serialize_event<S: serde::Serializer>(ev: &Arc<dyn Event>, ser: S) -> Result<S::Ok, S::Error> {
    let trait_obj: &dyn Event = ev.as_ref();
    trait_obj.serialize(ser)
}

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            seq: u64,
            ts_millis: u64,
            event: serde_json::Value,
        }
        let Raw { seq, ts_millis, event } = Raw::deserialize(de)?;
        let tag = event
            .get("event")
            .and_then(|t| t.as_str())
            .ok_or_else(|| D::Error::missing_field("event.event"))?
            .to_string();
        let event: Arc<dyn Event> = match Box::<dyn Event>::deserialize(&event) {
            Ok(ev) => Arc::from(ev),
            Err(e) if is_unregistered_tag(&e, &tag) => {
                Arc::new(Unknown::from_json(event).map_err(D::Error::custom)?)
            }
            Err(e) => return Err(D::Error::custom(format!("event `{tag}`: {e}"))),
        };
        Ok(Record { seq, ts_millis, event })
    }
}

/// Whether deserializing a `dyn Event` failed because `tag` is not registered. typetag exposes no
/// registry lookup; it reports an unregistered tag through serde's `unknown_variant` error, whose
/// message is matched here. The `unregistered_tag_detection` test pins that format.
fn is_unregistered_tag(err: &serde_json::Error, tag: &str) -> bool {
    err.to_string().starts_with(&format!("unknown variant `{tag}`"))
}

/// Durable storage for agents' durable events: spawn, message, and finish events, and custom events
/// recorded with [`Cx::record`](crate::Cx::record).
///
/// The runtime appends each durable event when it happens and waits for `append` to return before
/// the agent takes its next step, so an implementation must not return until the events are
/// durable. A failed append fails the agent. Every journaled event belongs to an agent.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Append `events` in order, assigning each the journal's next sequence number. A failed
    /// append may have persisted a prefix of `events`.
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<(), Error>;

    /// Every record of `agent`, in sequence order.
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>>;
}

/// Rebuild an agent's history from its journal records: the messages of its
/// `MessageAppended` events, in order. Every other event is ignored.
pub fn project(records: impl IntoIterator<Item = Record>) -> Vec<Arc<Message>> {
    let mut out = Vec::new();
    for r in records {
        if let Some(ma) = r.event.as_any().downcast_ref::<MessageAppended>() {
            out.push(ma.message.clone());
        }
    }
    out
}

/// Keeps nothing and loads nothing. The runtime uses it when no journal is installed.
pub struct NoopJournal;

#[async_trait]
impl Journal for NoopJournal {
    async fn append(&self, _events: &[Arc<dyn Event>]) -> Result<(), Error> {
        Ok(())
    }
    fn load(&self, _agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        Box::pin(futures::stream::empty())
    }
}

/// Milliseconds since the Unix epoch, for [`Record::ts_millis`].
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::event::AgentFinished;

    #[test]
    fn unregistered_tag_detection() {
        let err = Box::<dyn Event>::deserialize(&json!({"event": "no_such_event", "agent": 1}))
            .err()
            .unwrap();
        assert!(is_unregistered_tag(&err, "no_such_event"), "serde/typetag message changed: {err}");

        let agent = AgentId::new();
        let malformed = json!({"event": "agent_finished", "agent": "not-a-uuid"});
        let err = Box::<dyn Event>::deserialize(&malformed).err().unwrap();
        assert!(!is_unregistered_tag(&err, "agent_finished"), "{err}");

        // An unregistered block tag nested in a known event is not an unregistered event tag.
        let nested = json!({"event": "message_appended", "agent": agent,
            "message": {"role": "user", "content": [{"type": "no_such_block"}]}});
        let err = Box::<dyn Event>::deserialize(&nested).err().unwrap();
        assert!(!is_unregistered_tag(&err, "message_appended"), "{err}");
    }

    #[test]
    fn unregistered_tag_loads_as_unknown_and_saves_back_unchanged() {
        let agent = AgentId::new();
        let line = json!({
            "seq": 3, "ts_millis": 1,
            "event": {"event": "gone_event", "agent": agent, "x": {"nested": [1, 2]}},
        });
        let record: Record = serde_json::from_value(line.clone()).unwrap();
        let unknown = record.event.as_any().downcast_ref::<Unknown>().unwrap();
        assert_eq!(unknown.tag(), "gone_event");
        assert_eq!(unknown.data()["x"]["nested"], json!([1, 2]));
        assert_eq!(record.event.agent(), Some(agent));
        assert_eq!(serde_json::to_value(&record).unwrap(), line);

        let event: &dyn Event = record.event.as_ref();
        assert_eq!(serde_json::to_value(event).unwrap(), line["event"]);
    }

    #[test]
    fn unknown_without_an_agent_belongs_to_none() {
        let line = json!({"seq": 0, "ts_millis": 1, "event": {"event": "gone_event"}});
        let record: Record = serde_json::from_value(line).unwrap();
        assert_eq!(record.event.agent(), None);

        let line = json!({"seq": 0, "ts_millis": 1, "event": {"event": "gone_event", "agent": 1}});
        assert!(serde_json::from_value::<Record>(line).is_err());
    }

    #[test]
    fn malformed_known_event_is_an_error() {
        let line = json!({
            "seq": 0, "ts_millis": 1,
            "event": {"event": "agent_finished", "agent": "not-a-uuid"},
        });
        let err = serde_json::from_value::<Record>(line).err().unwrap();
        assert!(err.to_string().contains("agent_finished"), "got: {err}");
    }

    #[test]
    fn record_round_trips() {
        let agent = AgentId::new();
        let record = Record {
            seq: 7,
            ts_millis: 9,
            event: Arc::new(AgentFinished {
                agent,
                message: None,
                error: Some("boom".into()),
                cancel_cause: None,
            }),
        };
        let back: Record = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        let finished = back.event.as_any().downcast_ref::<AgentFinished>().unwrap();
        assert_eq!(finished.error.as_deref(), Some("boom"));
        assert_eq!((back.seq, back.ts_millis, back.event.agent()), (7, 9, Some(agent)));
    }
}
