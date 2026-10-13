use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Value;
use uuid::Uuid;

use crate::content::Content;
use crate::content::Message;
use crate::error::Stop;
use crate::id::AgentId;
use crate::lineage::Lineage;
use crate::provider::StopReason;
use crate::provider::Usage;

/// Something that happened in the runtime. A [durable](Event::durable) event is journaled before
/// the agent proceeds: the runtime records [`AgentSpawned`], [`MessageAppended`], and
/// [`AgentFinished`], and an agent records its own custom durable events. Every other event is
/// telemetry, delivered to subscribers best-effort and never journaled.
///
/// Only core defines event types; an extension defines a [`CustomEvent`], which travels as a
/// [`Custom`] event.
#[typetag::serde(tag = "event")]
pub trait Event: sealed::Sealed + std::fmt::Debug + Send + Sync + 'static {
    /// The agent the event belongs to; `None` for an event about the runtime as a whole, such as
    /// [`ObserverLagged`].
    fn agent(&self) -> Option<AgentId>;

    /// Whether the runtime journals this event.
    fn durable(&self) -> bool {
        false
    }

    /// The event as `Any`, for downcasting to its concrete type.
    fn as_any(&self) -> &dyn Any;
}

mod sealed {
    /// Implemented only by core's event types, so no other crate can implement
    /// [`Event`](super::Event).
    pub trait Sealed {}
}

macro_rules! sealed {
    ($($event:ty),* $(,)?) => { $(impl sealed::Sealed for $event {})* };
}

sealed!(
    AgentSpawned,
    ContextCheckpoint,
    AgentFinished,
    ModelCallStarted,
    ModelAttempt,
    ModelAttemptFailed,
    ThinkingDelta,
    TextDelta,
    MessageAppended,
    ToolCallRequested,
    ToolCallCompleted,
    ModelCallCompleted,
    ModelCallFailed,
    DeliveryDropped,
    ObserverLagged,
    Custom,
    UnknownEvent,
);

/// The serialized `event` tag of `event`, such as `message_appended`.
pub fn event_type(event: &dyn Event) -> &'static str {
    event.typetag_name()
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

/// Durable: an agent's history was replaced, by
/// [`Session::checkpoint_context`](crate::Session::checkpoint_context). Resuming starts from the
/// newest checkpoint and replays the messages appended after it. Earlier records stay in the
/// journal.
#[derive(Debug, Serialize, Deserialize)]
pub struct ContextCheckpoint {
    /// The owning agent.
    pub agent: AgentId,
    /// Serialization version. Currently one; unsupported versions fail resume.
    pub version: u32,
    /// The agent's lineage, unchanged by compaction.
    pub lineage: Lineage,
    /// Replacement model context. Original message records remain in the journal.
    pub messages: Vec<Arc<Message>>,
    /// Lifetime assistant-message count, not the count in the retained context.
    pub turn: u32,
    /// Why the model stopped, when the last message is a model reply; `None` otherwise.
    #[serde(deserialize_with = "required")]
    pub last_stop: Option<StopReason>,
    /// The usage of the call that produced that reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_usage: Option<Usage>,
}

#[typetag::serde(name = "context_checkpoint")]
impl Event for ContextCheckpoint {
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
    pub cancel_cause: Option<Stop>,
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

/// Telemetry: a model call is starting: a [`Session::call`](crate::Session::call) or a
/// [`Session::sample`](crate::Session::sample). Every call then ends with exactly one
/// [`ModelCallCompleted`] or [`ModelCallFailed`].
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelCallStarted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent; see
    /// [`Cx::model_call_id`](crate::Cx::model_call_id).
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts: one more than
    /// [`Cx::turn`](crate::Cx::turn). `None` for a [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
}

#[typetag::serde(name = "model_call_started")]
impl Event for ModelCallStarted {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: the model terminal is sending a request to the provider. A middleware that retries
/// runs the terminal again, so a new attempt within one call means the text and thinking deltas
/// streamed since the call's previous attempt were discarded. A middleware that answers without
/// calling the provider, such as a cache hit, makes no attempt.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelAttempt {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent; see
    /// [`Cx::model_call_id`](crate::Cx::model_call_id).
    pub call: u64,
    /// 1 for the first attempt of the call, counting up with each retry.
    pub attempt: u32,
    /// The model requested, from the request's [`ModelParams::model`](crate::ModelParams::model);
    /// `None` for the provider's default.
    pub model: Option<String>,
}

#[typetag::serde(name = "model_attempt")]
impl Event for ModelAttempt {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: an attempt reported by [`ModelAttempt`] failed. Its streamed deltas are void; a
/// middleware may retry with a new attempt.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelAttemptFailed {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent; see
    /// [`Cx::model_call_id`](crate::Cx::model_call_id).
    pub call: u64,
    /// The attempt, as in [`ModelAttempt`].
    pub attempt: u32,
    /// What went wrong.
    pub error: String,
}

#[typetag::serde(name = "model_attempt_failed")]
impl Event for ModelAttemptFailed {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: a piece of streamed model reasoning.
#[derive(Debug, Serialize, Deserialize)]
pub struct ThinkingDelta {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent; see
    /// [`Cx::model_call_id`](crate::Cx::model_call_id).
    pub call: u64,
    /// The streamed reasoning text.
    pub text: String,
}

#[typetag::serde(name = "thinking_delta")]
impl Event for ThinkingDelta {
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
    /// The model call, numbered from 1 in each run of the agent; see
    /// [`Cx::model_call_id`](crate::Cx::model_call_id).
    pub call: u64,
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
    /// Tokens the model call that produced the message used; `None` for a message no model call
    /// produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Why the model stopped, for a message a model call produced; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopReason>,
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
    /// The tool use the call answers.
    pub tool_use: String,
    /// The tool name.
    pub name: String,
    /// The tool's arguments.
    pub input: serde_json::Value,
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

/// Telemetry: a tool call finished, successfully or not, and its result was appended.
#[derive(Debug, Serialize, Deserialize)]
pub struct ToolCallCompleted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The tool use the call answers.
    pub tool_use: String,
    /// The tool name.
    pub name: String,
    /// What the tool returned, or the error text when `is_error`: the content of the call's
    /// tool result.
    #[serde(deserialize_with = "crate::content::deserialize_content")]
    pub content: Content,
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

/// Telemetry: a model call succeeded. For a [`Session::call`](crate::Session::call) its reply has
/// been appended; a [`Session::sample`](crate::Session::sample)'s has not.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelCallCompleted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent; see
    /// [`Cx::model_call_id`](crate::Cx::model_call_id).
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts: one more than
    /// [`Cx::turn`](crate::Cx::turn). `None` for a [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
    /// Why the model stopped.
    pub stop: StopReason,
    /// Tokens the call used.
    pub usage: Usage,
}

#[typetag::serde(name = "model_call_completed")]
impl Event for ModelCallCompleted {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: a model call failed or was cancelled, and appended nothing.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelCallFailed {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent; see
    /// [`Cx::model_call_id`](crate::Cx::model_call_id).
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts: one more than
    /// [`Cx::turn`](crate::Cx::turn). `None` for a [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
    /// What went wrong.
    pub error: String,
}

#[typetag::serde(name = "model_call_failed")]
impl Event for ModelCallFailed {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Telemetry: a delivery queued in an agent's inbox was discarded without being handled, though
/// its `send` had succeeded. A request's sender also learns of it from its failed `request`.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeliveryDropped {
    /// The agent whose inbox held the delivery: the recipient.
    pub agent: AgentId,
    /// The sender, as [`Delivery::from`](crate::Delivery::from) reports it.
    pub from: Option<AgentId>,
    /// The request's [`correlation`](crate::Delivery::correlation); `None` for a plain send.
    pub correlation: Option<Uuid>,
    /// Why it was discarded.
    pub reason: DropReason,
}

#[typetag::serde(name = "delivery_dropped")]
impl Event for DeliveryDropped {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Why a [`DeliveryDropped`] delivery was discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DropReason {
    /// It was still queued when its recipient stopped: the agent finished, its spawn failed after
    /// taking the [`Mailbox`](crate::Mailbox) reserving the id, or that mailbox was dropped before
    /// any agent took it.
    Finished,
    /// It was a request whose sender had stopped waiting, and the recipient's policy discarded
    /// it ([`Delivery::is_withdrawn`](crate::Delivery::is_withdrawn)).
    Withdrawn,
    /// The recipient's policy discarded it with
    /// [`Session::discard`](crate::Session::discard). A request among them was answered with an
    /// error reply.
    Discarded,
}

/// Telemetry sent only to an [`Events`](crate::Events) subscription whose queue overflowed:
/// `dropped` events were discarded from its queue since it last received one of these. The queue
/// drops telemetry before any durable event, oldest first, so the dropped events need not be
/// contiguous: events it receives next may have been emitted before some of them. It concerns the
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

#[typetag::serde(name = "custom")]
impl Event for Custom {
    fn agent(&self) -> Option<AgentId> {
        Some(self.agent)
    }
    fn durable(&self) -> bool {
        self.durable
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An event whose tag is not registered in this process, kept verbatim. It serializes back to the
/// JSON it was read from, original tag included, so re-saving or forwarding it loses nothing.
/// Deserializing a [`Record`](crate::Record) produces it for an unregistered tag.
#[derive(Debug)]
pub struct UnknownEvent {
    agent: Option<AgentId>,
    tag: &'static str,
    data: Map<String, Value>,
}

impl UnknownEvent {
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
impl Serialize for UnknownEvent {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        self.data.serialize(ser)
    }
}

// Implemented by hand rather than with `#[typetag::serde]`: the tag written on serialization is
// the original one, and `UnknownEvent` is never looked up by tag when deserializing. It is durable
// because only journals, which hold durable events, produce it.
impl Event for UnknownEvent {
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
pub(crate) fn intern(tag: &str) -> &'static str {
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
