use std::sync::Arc;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::Error as _;
use serde::ser::SerializeMap as _;
use serde_json::Map;
use serde_json::Value;
use uuid::Uuid;

use crate::content::Content;
use crate::content::Message;
use crate::error::CancelCause;
use crate::id::AgentId;
use crate::lineage::Lineage;
use crate::provider::StopReason;
use crate::provider::Usage;
use crate::spawn::Lifetime;

macro_rules! events {
    ($($variant:ident = $tag:literal,)*) => {
        /// Something that happened in the runtime, serialized as a JSON object of its payload's
        /// fields and its [`tag`](Self::tag) under `event`. A [durable](Self::is_durable) event is
        /// journaled before the agent proceeds; every other event is telemetry, sent to
        /// subscribers best-effort and never journaled. An extension's events travel as
        /// [`Custom`].
        #[derive(Debug, Serialize)]
        #[serde(tag = "event")]
        #[non_exhaustive]
        pub enum Event {
            $(
                #[doc = concat!("A [`", stringify!($variant), "`] event.")]
                #[serde(rename = $tag)]
                $variant($variant),
            )*
            /// An event with a tag this build does not know.
            #[serde(untagged)]
            Unknown(UnknownEvent),
        }

        impl Event {
            /// The event's serialized tag, such as `"message_appended"`.
            pub fn tag(&self) -> &str {
                match self {
                    $(Event::$variant(_) => $tag,)*
                    Event::Unknown(event) => event.tag(),
                }
            }

            /// The event tagged `tag` with fields `data`, [`Event::Unknown`] for an unknown tag.
            fn from_tagged(tag: String, data: Map<String, Value>) -> Result<Self, String> {
                let known = match tag.as_str() {
                    $($tag => $variant::deserialize(Value::Object(data)).map(Event::$variant),)*
                    _ => return UnknownEvent::new(tag, data).map(Event::Unknown),
                };
                known.map_err(|e| format!("event `{tag}`: {e}"))
            }
        }

        $(
            impl From<$variant> for Event {
                fn from(event: $variant) -> Self {
                    Event::$variant(event)
                }
            }
        )*
    };
}

events! {
    AgentSpawned = "agent_spawned",
    ContextCheckpoint = "context_checkpoint",
    AgentFinished = "agent_finished",
    ModelCallStarted = "model_call_started",
    ModelAttemptStarted = "model_attempt_started",
    ModelAttemptFailed = "model_attempt_failed",
    ThinkingDelta = "thinking_delta",
    TextDelta = "text_delta",
    ToolInputDelta = "tool_input_delta",
    MessageAppended = "message_appended",
    Interrupted = "interrupted",
    ToolCallStarted = "tool_call_started",
    ToolCallCompleted = "tool_call_completed",
    ModelCallCompleted = "model_call_completed",
    ModelCallFailed = "model_call_failed",
    DeliveryDropped = "delivery_dropped",
    Lagged = "lagged",
    Custom = "custom",
}

impl Event {
    /// The agent the event belongs to; `None` for an event about the runtime as a whole, such as
    /// [`Lagged`].
    pub fn agent(&self) -> Option<AgentId> {
        match self {
            Event::AgentSpawned(AgentSpawned { agent, .. })
            | Event::ContextCheckpoint(ContextCheckpoint { agent, .. })
            | Event::AgentFinished(AgentFinished { agent, .. })
            | Event::ModelCallStarted(ModelCallStarted { agent, .. })
            | Event::ModelAttemptStarted(ModelAttemptStarted { agent, .. })
            | Event::ModelAttemptFailed(ModelAttemptFailed { agent, .. })
            | Event::ThinkingDelta(ThinkingDelta { agent, .. })
            | Event::TextDelta(TextDelta { agent, .. })
            | Event::ToolInputDelta(ToolInputDelta { agent, .. })
            | Event::MessageAppended(MessageAppended { agent, .. })
            | Event::Interrupted(Interrupted { agent, .. })
            | Event::ToolCallStarted(ToolCallStarted { agent, .. })
            | Event::ToolCallCompleted(ToolCallCompleted { agent, .. })
            | Event::ModelCallCompleted(ModelCallCompleted { agent, .. })
            | Event::ModelCallFailed(ModelCallFailed { agent, .. })
            | Event::DeliveryDropped(DeliveryDropped { agent, .. })
            | Event::Custom(Custom { agent, .. }) => Some(*agent),
            Event::Lagged(_) => None,
            Event::Unknown(event) => event.agent,
        }
    }

    /// Whether the runtime journals this event.
    pub fn is_durable(&self) -> bool {
        match self {
            Event::AgentSpawned(_)
            | Event::ContextCheckpoint(_)
            | Event::AgentFinished(_)
            | Event::MessageAppended(_)
            | Event::Interrupted(_)
            | Event::ModelCallCompleted(_)
            | Event::Unknown(_) => true,
            Event::Custom(custom) => custom.durable,
            Event::ModelCallStarted(_)
            | Event::ModelAttemptStarted(_)
            | Event::ModelAttemptFailed(_)
            | Event::ThinkingDelta(_)
            | Event::TextDelta(_)
            | Event::ToolInputDelta(_)
            | Event::ToolCallStarted(_)
            | Event::ToolCallCompleted(_)
            | Event::ModelCallFailed(_)
            | Event::DeliveryDropped(_)
            | Event::Lagged(_) => false,
        }
    }
}

/// An unknown tag reads as [`Event::Unknown`]; any other malformed event is an error.
impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let mut data = match Value::deserialize(de)? {
            Value::Object(data) => data,
            other => {
                return Err(D::Error::custom(format!(
                    "an event must be a JSON object, got: {other}"
                )));
            }
        };
        let tag = match data.shift_remove("event") {
            Some(Value::String(tag)) => tag,
            Some(other) => {
                return Err(D::Error::custom(format!("event tag must be a string, got: {other}")));
            }
            None => return Err(D::Error::custom("event has no `event` tag")),
        };
        Event::from_tagged(tag, data).map_err(D::Error::custom)
    }
}

/// Durable: an agent was spawned or resumed.
#[derive(Debug, Serialize, Deserialize)]
pub struct AgentSpawned {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The agent's ancestors. A resumed agent keeps the lineage it was first spawned with.
    pub lineage: Lineage,
    /// The agent's [`Policy::name`](crate::Policy::name).
    pub policy: String,
    /// The [`name`](crate::Agent::name) of the agent given to this spawn, if it has one. A
    /// resume journals the name it was given, so an agent's spawns may name it differently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The agent continues a journaled history rather than starting fresh.
    #[serde(default)]
    pub resumed: bool,
    /// The parent's tool use whose call spawned the agent, if a tool spawned it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use: Option<String>,
    /// What ends the agent in this run: the [`Lifetime`] a sub-agent was spawned with, and
    /// [`Lifetime::Detached`] for a root agent and for a resumed one, which run under the
    /// runtime. `None` in records journaled before lifetimes were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<Lifetime>,
}

/// Durable: an agent's history was replaced, by
/// [`Session::checkpoint_context`](crate::Session::checkpoint_context). Resuming starts from the
/// newest checkpoint and replays the messages appended after it. Earlier records stay in the
/// journal unless a backend removes them; see [`Journal`](crate::Journal).
#[derive(Debug, Serialize, Deserialize)]
pub struct ContextCheckpoint {
    /// The owning agent.
    pub agent: AgentId,
    /// Serialization version, [`ContextCheckpoint::VERSION`]; other versions fail resume.
    pub version: u32,
    /// The agent's lineage, unchanged by compaction.
    pub lineage: Lineage,
    /// Replacement model context. Original message records remain in the journal unless a
    /// backend removes them; see [`Journal`](crate::Journal).
    pub messages: Vec<Arc<Message>>,
    /// Lifetime assistant-message count, not the count in the retained context.
    pub turn: u32,
    /// Why the model stopped, when the last message is a model reply; `None` otherwise.
    #[serde(deserialize_with = "required")]
    pub last_stop: Option<StopReason>,
    /// The usage of the call that produced that reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_usage: Option<Usage>,
    /// Whether the agent's latest work had ended in an interrupt with nothing appended since
    /// ([`Session::is_interrupted`](crate::Session::is_interrupted)).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
}

impl ContextCheckpoint {
    /// The version this build writes and reads.
    pub const VERSION: u32 = 1;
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

/// Telemetry: a model call is starting: a [`Session::call`](crate::Session::call) or a
/// [`Session::sample`](crate::Session::sample). Every call then ends with exactly one
/// [`ModelCallCompleted`] or [`ModelCallFailed`].
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelCallStarted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts: one more than
    /// [`Cx::turn`](crate::Cx::turn). `None` for a [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
}

/// Telemetry: the model terminal is sending a request to the provider. A middleware that retries
/// runs the terminal again, so a new attempt within one call means the deltas streamed since the
/// call's previous attempt were discarded. A middleware that answers without calling the
/// provider, such as a cache hit, makes no attempt.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelAttemptStarted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// 1 for the first attempt of the call, counting up with each retry.
    pub attempt: u32,
    /// The model requested: the provider's [`model`](crate::Provider::model).
    pub model: String,
}

/// Telemetry: an attempt reported by [`ModelAttemptStarted`] failed. Its streamed deltas are void;
/// a middleware may retry with a new attempt.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelAttemptFailed {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// The attempt, as in [`ModelAttemptStarted`].
    pub attempt: u32,
    /// What went wrong.
    pub error: String,
}

/// Telemetry: a piece of streamed model reasoning.
#[derive(Debug, Serialize, Deserialize)]
pub struct ThinkingDelta {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// The streamed reasoning text.
    pub text: String,
}

/// Telemetry: a piece of streamed model text.
#[derive(Debug, Serialize, Deserialize)]
pub struct TextDelta {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// The streamed text.
    pub text: String,
}

/// Telemetry: a piece of a tool use's input as the model streams it. The tool use's input in the
/// appended reply is authoritative.
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolInputDelta {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// The tool use the input belongs to.
    pub tool_use: String,
    /// The tool's name.
    pub name: String,
    /// The streamed piece of JSON text, which need not be valid JSON on its own.
    pub json: String,
}

/// Durable: a message was appended to an agent's history.
#[derive(Debug, Serialize, Deserialize)]
pub struct MessageAppended {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The appended message.
    pub message: Arc<Message>,
    /// Tokens the model call that produced the message used; `None` for a message no model call
    /// produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Why the model stopped, for a message a model call produced; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopReason>,
}

/// Durable: a session call reported an interrupt of the agent's work
/// ([`Error::Interrupted`](crate::Error::Interrupted)). It is journaled together with what the
/// interrupt left in the history, in one append and after it: the `cancelled` results of the tool
/// calls it stopped, the reply it cut off, and its note. A resumed agent with nothing appended
/// after it reads as interrupted ([`Session::is_interrupted`](crate::Session::is_interrupted)).
#[derive(Debug, Serialize, Deserialize)]
pub struct Interrupted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// Whether the message appended just before this event is the interrupt's note.
    pub note: bool,
}

/// Telemetry: a tool call started running through the tool chain, as [`Session::dispatch`]
/// runs one answering the model and [`Cx::invoke_tool`] runs one a tool, policy or middleware
/// makes. Every one ends with exactly one [`ToolCallCompleted`]. A dispatched call waiting for the
/// concurrency limit has not started; one the dispatch stops before it starts never does, and ends
/// with only a [`ToolCallCompleted`].
///
/// [`Session::dispatch`]: crate::Session::dispatch
/// [`Cx::invoke_tool`]: crate::Cx::invoke_tool
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallStarted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The call's id: the tool use it answers, or for an invoked call its
    /// [`ToolCallReq::id`](crate::ToolCallReq::id).
    pub tool_use: String,
    /// The tool name.
    pub name: String,
    /// The tool's arguments.
    pub input: serde_json::Value,
    /// Where the call came from.
    pub origin: ToolCallOrigin,
}

/// Telemetry: a tool call finished, successfully or not. For a call answering the model its
/// result was appended; an invoked call's result went to its caller.
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallCompleted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The call's id, as in its [`ToolCallStarted`].
    pub tool_use: String,
    /// The tool name.
    pub name: String,
    /// What the tool returned, or the error text when `is_error`: for a call answering the
    /// model, the content of its tool result. An invoked call dropped before it finished reads
    /// `cancelled`.
    #[serde(deserialize_with = "crate::content::deserialize_content")]
    pub content: Content,
    /// Whether the result is an error.
    pub is_error: bool,
    /// Where the call came from, as in its [`ToolCallStarted`].
    pub origin: ToolCallOrigin,
}

/// Where a tool call came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolCallOrigin {
    /// It answers a tool use in the agent's history:
    /// [`Session::dispatch`](crate::Session::dispatch) ran it, and its result is appended as a
    /// tool result.
    Model,
    /// [`Cx::invoke_tool`](crate::Cx::invoke_tool) made it. Nothing is appended for it; its result
    /// went to its caller.
    Invoked {
        /// The id of the tool call whose tool made it
        /// ([`ToolCallReq::id`](crate::ToolCallReq::id)), so calls nest into a tree;
        /// `None` when it was made outside a tool call, as by a policy or a model-call
        /// middleware.
        parent: Option<String>,
    },
}

/// Durable: a model call succeeded. A [`Session::call`](crate::Session::call) journals it right
/// after its reply's [`MessageAppended`], in the same append; a
/// [`Session::sample`](crate::Session::sample) journals it alone, and appends no reply.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelCallCompleted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent, so journaled calls of different
    /// runs can share a number.
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts: one more than
    /// [`Cx::turn`](crate::Cx::turn). `None` for a [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
    /// Why the model stopped.
    pub stop: StopReason,
    /// Tokens the call used.
    pub usage: Usage,
}

/// Telemetry: a model call failed or was cancelled, and appended nothing, except an interrupted
/// [`Session::call`](crate::Session::call)'s cut-off reply.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelCallFailed {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts: one more than
    /// [`Cx::turn`](crate::Cx::turn). `None` for a [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
    /// What went wrong.
    pub error: String,
}

/// Telemetry: a delivery queued in an agent's inbox was discarded without being handled, though
/// its `send` had succeeded. A request's sender also learns of it from its failed `request`.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeliveryDropped {
    /// The agent whose inbox held the delivery: the recipient.
    pub agent: AgentId,
    /// The sender, as [`Delivery::from`](crate::Delivery::from) reports it.
    pub from: AgentId,
    /// The id pairing the request with its reply; `None` for a plain send.
    pub correlation: Option<Uuid>,
    /// Why it was discarded.
    pub reason: DropReason,
}

/// Why a [`DeliveryDropped`] delivery was discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DropReason {
    /// It was still queued when its recipient stopped: the agent finished, its spawn failed after
    /// taking the [`InboxReservation`](crate::InboxReservation) reserving the id, or that
    /// reservation was dropped before any agent took it.
    Finished,
    /// It was a request whose sender had stopped waiting, and the recipient's policy discarded
    /// it ([`Delivery::is_withdrawn`](crate::Delivery::is_withdrawn)).
    Withdrawn,
    /// The recipient's policy discarded it with
    /// [`Session::discard`](crate::Session::discard). A discarded request is answered with an
    /// error reply.
    Discarded,
}

/// Telemetry sent only to an [`Events`](crate::Events) subscription whose queue overflowed:
/// `dropped` events were discarded from its queue since it last received one of these. The queue
/// drops telemetry before any durable event, oldest first, so the dropped events need not be
/// contiguous: events it receives next may have been emitted before some of them.
#[derive(Debug, Serialize, Deserialize)]
pub struct Lagged {
    /// Number of events discarded.
    pub dropped: u64,
}

/// An event type an extension defines: a value it sends with [`Cx::emit`](crate::Cx::emit) as
/// telemetry, or journals with [`Cx::record`](crate::Cx::record). It travels as a [`Custom`]
/// event holding its JSON, which readers turn back into it with [`Custom::parse`] or
/// [`Record::custom`](crate::Record::custom); each of them parses the JSON again.
pub trait CustomEvent: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// The name that tells this event from other custom events, unique in the process. Two types
    /// with one name parse as each other, so namespace it, as in `"my_crate.approval"`.
    const KIND: &'static str;
}

/// A [`CustomEvent`] an agent sent: telemetry from [`Cx::emit`](crate::Cx::emit), or durable from
/// [`Cx::record`](crate::Cx::record).
#[derive(Debug, Serialize, Deserialize)]
pub struct Custom {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The event's [`CustomEvent::KIND`].
    pub kind: String,
    /// The event as JSON.
    pub data: Value,
    /// Whether it was recorded, and so journaled, rather than emitted.
    pub durable: bool,
}

impl Custom {
    /// The event as `E`; `None` when it is another kind of custom event.
    pub fn parse<E: CustomEvent>(&self) -> Option<serde_json::Result<E>> {
        (self.kind == E::KIND).then(|| E::deserialize(&self.data))
    }
}

/// An event whose tag this build does not know. It serializes back to the JSON it was read from,
/// with its tag first and its other fields in their original order. It is durable.
#[derive(Debug)]
pub struct UnknownEvent {
    agent: Option<AgentId>,
    tag: String,
    data: Map<String, Value>,
}

impl UnknownEvent {
    /// `data` is the event's JSON object without its tag.
    fn new(tag: String, data: Map<String, Value>) -> Result<Self, String> {
        let agent = data.get("agent").cloned().unwrap_or(Value::Null);
        let agent =
            serde_json::from_value(agent).map_err(|e| format!("event `{tag}`: agent: {e}"))?;
        Ok(Self { agent, tag, data })
    }

    /// The event's original tag.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The event's fields, excluding its tag.
    pub fn data(&self) -> &Map<String, Value> {
        &self.data
    }
}

impl Serialize for UnknownEvent {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut map = ser.serialize_map(Some(self.data.len() + 1))?;
        map.serialize_entry("event", &self.tag)?;
        for (key, value) in &self.data {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}
