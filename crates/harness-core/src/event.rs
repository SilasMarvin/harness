use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::cancel::CancelCause;
use crate::content::Message;
use crate::id::AgentId;
use crate::lineage::Lineage;
use crate::provider::StopReason;

/// Something that happened in the runtime. A [durable](Event::durable) event is journaled before
/// the agent proceeds: the runtime records [`AgentSpawned`], [`MessageAppended`], and
/// [`AgentFinished`], and an agent records its own custom durable events. Every other event is
/// telemetry, delivered to observers and subscribers best-effort and never journaled.
///
/// Implement it with `#[typetag::serde]` to define a custom event. Emit a telemetry event with
/// [`Cx::emit`](crate::Cx::emit) and record a durable one with [`Cx::record`](crate::Cx::record).
#[typetag::serde(tag = "event")]
pub trait Event: std::fmt::Debug + Send + Sync + 'static {
    /// The agent the event belongs to; `None` for an event about the runtime as a whole, such as
    /// [`ObserverLagged`].
    fn agent(&self) -> Option<AgentId>;

    /// Whether the runtime journals this event. [`Cx::emit`](crate::Cx::emit) rejects durable
    /// events; [`Cx::record`](crate::Cx::record) accepts only durable ones.
    fn durable(&self) -> bool {
        false
    }

    /// The event as `Any`, for downcasting to its concrete type.
    fn as_any(&self) -> &dyn Any;
}

/// Durable: an agent was spawned or resumed.
#[derive(Debug, Serialize, Deserialize)]
pub struct AgentSpawned {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The agent's ancestors. A resumed agent keeps the lineage it was first spawned with.
    pub lineage: Lineage,
    /// Type name of the agent's [`Policy`](crate::Policy).
    pub policy: String,
    /// The agent continues a journaled history rather than starting fresh.
    #[serde(default)]
    pub resumed: bool,
}

#[typetag::serde(name = "agent_spawned")]
impl Event for AgentSpawned {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn durable(&self) -> bool {
        true
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Durable: an agent's policy returned and the agent stopped running.
#[derive(Debug, Serialize, Deserialize)]
pub struct AgentFinished {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The message the agent's policy returned, or `None` if it failed.
    #[serde(deserialize_with = "required")]
    pub message: Option<Arc<Message>>,
    /// The agent's error, or `None` if it succeeded.
    pub error: Option<String>,
    /// Why the agent was cancelled, whatever its policy returned; `None` if it was not.
    #[serde(deserialize_with = "required")]
    pub cancel_cause: Option<CancelCause>,
}

/// Deserializes an `Option` field that must be present, where serde would otherwise read a missing
/// one as `None`.
fn required<'de, D, T>(de: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(de)
}

#[typetag::serde(name = "agent_finished")]
impl Event for AgentFinished {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn durable(&self) -> bool {
        true
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: a model call is starting.
#[derive(Debug, Serialize, Deserialize)]
pub struct TurnStarted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The agent's turn counter for this call, starting at 1.
    pub turn: u32,
}

#[typetag::serde(name = "turn_started")]
impl Event for TurnStarted {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: a piece of streamed model text.
#[derive(Debug, Serialize, Deserialize)]
pub struct TextDelta {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The streamed text.
    pub text: String,
}

#[typetag::serde(name = "text_delta")]
impl Event for TextDelta {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Durable: a message was appended to an agent's history.
#[derive(Debug, Serialize, Deserialize)]
pub struct MessageAppended {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The appended message.
    pub message: Arc<Message>,
}

#[typetag::serde(name = "message_appended")]
impl Event for MessageAppended {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn durable(&self) -> bool {
        true
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: the model asked for a tool call.
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallRequested {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The tool use id.
    pub id: String,
    /// The tool name.
    pub name: String,
}

#[typetag::serde(name = "tool_call_requested")]
impl Event for ToolCallRequested {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: a tool call finished, successfully or not.
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallCompleted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The tool use id.
    pub id: String,
    /// Whether the tool result is an error.
    pub is_error: bool,
}

#[typetag::serde(name = "tool_call_completed")]
impl Event for ToolCallCompleted {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: a model call finished and its reply was appended.
#[derive(Debug, Serialize, Deserialize)]
pub struct TurnCompleted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The turn counter of the call.
    pub turn: u32,
    /// Why the model stopped.
    pub stop: StopReason,
}

#[typetag::serde(name = "turn_completed")]
impl Event for TurnCompleted {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry sent only to an [`Observer`](crate::Observer) whose queue overflowed: `dropped`
/// events were discarded, oldest first, just before the events it receives next. It concerns the
/// runtime rather than one agent, so [`agent`](Event::agent) is `None`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ObserverLagged {
    /// Number of events discarded.
    pub dropped: u64,
}

#[typetag::serde(name = "observer_lagged")]
impl Event for ObserverLagged {
    fn agent(&self) -> Option<AgentId> {
        None
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry defined by an extension, carrying arbitrary JSON.
#[derive(Debug, Serialize, Deserialize)]
pub struct Custom {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// Extension-chosen name distinguishing kinds of custom event.
    pub kind: String,
    /// The payload.
    pub data: serde_json::Value,
}

#[typetag::serde(name = "custom")]
impl Event for Custom {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An event whose tag is not registered in this process, kept verbatim. It serializes back to the
/// JSON it was read from, original tag included, so re-saving or forwarding it loses nothing.
/// Deserializing a [`Record`](crate::Record) produces it for an unregistered tag.
#[derive(Debug)]
pub struct Unknown {
    agent: Option<AgentId>,
    tag: &'static str,
    data: Map<String, Value>,
}

impl Unknown {
    /// `data` is the event's JSON object, holding its `event` tag and, optionally, `agent`.
    pub(crate) fn from_json(data: Value) -> Result<Self, String> {
        let Value::Object(mut data) = data else {
            return Err(format!("an event must be a JSON object, got: {data}"));
        };
        let tag = match data.remove("event") {
            Some(Value::String(tag)) => intern(&tag),
            other => return Err(format!("event tag must be a string, got: {other:?}")),
        };
        let agent = data.get("agent").cloned().unwrap_or(Value::Null);
        let agent =
            serde_json::from_value(agent).map_err(|e| format!("event `{tag}`: agent: {e}"))?;
        Ok(Self { agent, tag, data })
    }

    /// The event's original tag.
    pub fn tag(&self) -> &str {
        self.tag
    }

    /// The event's fields, excluding its tag.
    pub fn data(&self) -> &Map<String, Value> {
        &self.data
    }
}

// Writes the event's fields; the `Event` serializer adds the `event` tag.
impl Serialize for Unknown {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        self.data.serialize(ser)
    }
}

// Implemented by hand rather than with `#[typetag::serde]`: the tag written on serialization is
// the original one, and `Unknown` is never looked up by tag when deserializing. It is durable
// because only journals, which hold durable events, produce it.
impl Event for Unknown {
    fn agent(&self) -> Option<AgentId> {
        self.agent
    }
    fn durable(&self) -> bool {
        true
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn typetag_name(&self) -> &'static str {
        self.tag
    }
    fn typetag_deserialize(&self) {}
}

/// A `'static` copy of `tag`, allocated once per distinct tag.
fn intern(tag: &str) -> &'static str {
    static TAGS: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Default::default);
    let mut tags = TAGS.lock();
    match tags.get(tag) {
        Some(interned) => interned,
        None => {
            let interned: &'static str = Box::leak(tag.to_owned().into_boxed_str());
            tags.insert(interned);
            interned
        }
    }
}
