//! Event payloads: the value each [`Event`](crate::Event) variant holds, and [`CustomEvent`] for
//! an extension's own events.

use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::ser::SerializeMap as _;
use serde_json::Map;
use serde_json::Value;
use uuid::Uuid;

use crate::content::Content;
use crate::content::Message;
use crate::error::CancelCause;
use crate::error::ErrorKind;
use crate::error::ToolErrorKind;
use crate::id::AgentId;
use crate::lineage::Lineage;
use crate::provider::StopReason;
use crate::provider::Usage;
use crate::spawn::Lifetime;

/// Durable: an agent was spawned or resumed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// For a resume, the sequence of the newest record of the agent it read. The journal refuses
    /// the event with [`Error::StaleResume`](crate::Error::StaleResume) unless that record is
    /// still the agent's newest; see [`Journal::append`](crate::Journal::append). It names a
    /// record of the journal the event is appended to, so clear it to copy the event to another.
    /// `None` for a new agent, and for a resume journaled without the check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// The parent's tool use whose call spawned the agent, or resumed it with
    /// [`Cx::resume`](crate::Cx::resume), if a tool did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use: Option<String>,
    /// What ends the agent in this run: the [`Lifetime`] a sub-agent was spawned or resumed with
    /// through a [`Cx`](crate::Cx), and [`Lifetime::Detached`] for an agent that a
    /// [`Harness`](crate::Harness) spawned or resumed, which runs under the runtime. `None` in
    /// records journaled before lifetimes were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<Lifetime>,
}

impl AgentSpawned {
    /// Whether the agent runs under the runtime in this run, and not under an agent or a call that
    /// ends it: its [`lifetime`](Self::lifetime) is [`Lifetime::Detached`], or is not recorded and
    /// it is a root agent.
    pub fn is_detached(&self) -> bool {
        match self.lifetime {
            Some(lifetime) => lifetime == Lifetime::Detached,
            None => self.lineage.parent().is_none(),
        }
    }
}

/// Durable: an agent's history was replaced, by
/// [`Session::checkpoint_context`](crate::Session::checkpoint_context). Resuming starts from the
/// newest checkpoint and replays the messages appended after it. Earlier records stay in the
/// journal unless a backend removes them; see [`Journal`](crate::Journal).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Durable: an agent's policy returned and the agent stopped running. It is the last event of the
/// agent's run, telemetry included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentFinished {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The message the agent's policy returned, or `None` if it failed.
    #[serde(deserialize_with = "required")]
    pub message: Option<Arc<Message>>,
    /// The agent's error, or `None` if it succeeded.
    pub error: Option<String>,
    /// The kind of `error`; `None` if there is none, or if the event was journaled before kinds
    /// were.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "any_error_kind")]
    pub error_kind: Option<ErrorKind>,
    /// Why the agent was cancelled, whatever its policy returned; `None` if it was not.
    #[serde(deserialize_with = "required")]
    pub cancel_cause: Option<CancelCause>,
}

impl AgentFinished {
    /// How the run ended, and so whether it [has work left](RunEnd::has_work_left). A cancelled
    /// agent whose policy still returned a message is done.
    pub fn end(&self) -> RunEnd {
        match (&self.message, self.cancel_cause) {
            (Some(message), _) => RunEnd::Done(message.clone()),
            (None, Some(cause)) => RunEnd::Stopped(cause),
            (None, None) => {
                let error = self.error.clone().unwrap_or_default();
                let failure = RunFailure { error, kind: self.error_kind.clone() };
                match failure.kind {
                    Some(ErrorKind::Journal) => RunEnd::Lost(failure),
                    _ => RunEnd::Failed(failure),
                }
            }
        }
    }
}

/// How a run of an agent ended, as [`AgentFinished::end`] says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEnd {
    /// The agent's policy returned this message.
    Done(Arc<Message>),
    /// The agent was cancelled or shut down before its policy returned a message.
    Stopped(CancelCause),
    /// The agent failed, and nothing had stopped it. Whether a resume would fare better depends on
    /// the kind of the failure and on the program.
    Failed(RunFailure),
    /// The journal failed the agent, or a sub-agent that one of its calls ran with
    /// [`Cx::call_agent`](crate::Cx::call_agent), or the agent's policy returned an
    /// [`Error::Journal`](crate::Error::Journal) of its own, and nothing had stopped the agent.
    /// That says nothing of its work, which a resume goes on with.
    Lost(RunFailure),
}

impl RunEnd {
    /// Whether the run was cut short, so that a resume goes on with its work: it was
    /// [`Stopped`](Self::Stopped) or [`Lost`](Self::Lost). To stop an agent's work for good,
    /// [interrupt](crate::AgentHandle::interrupt) it, or [abandon](crate::Harness::abandon) the
    /// agent once it has ended.
    pub fn has_work_left(&self) -> bool {
        match self {
            RunEnd::Stopped(_) | RunEnd::Lost(_) => true,
            RunEnd::Done(_) | RunEnd::Failed(_) => false,
        }
    }
}

/// Why an agent's run failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct RunFailure {
    /// The text of its error, as in [`AgentFinished::error`].
    pub error: String,
    /// The kind of that error; `None` if the journal does not say it.
    pub kind: Option<ErrorKind>,
}

/// Reads a kind of any shape, which a later build may have journaled, as [`ErrorKind::Other`] if
/// this build does not know the shape.
fn any_error_kind<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<ErrorKind>, D::Error> {
    let kind = Option::<Value>::deserialize(de)?;
    Ok(kind.map(|kind| ErrorKind::deserialize(kind).unwrap_or(ErrorKind::Other)))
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCallStarted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts: one more than
    /// [`Cx::turn`](crate::Cx::turn), and so than the assistant messages appended over the agent's
    /// life, a cut-off reply included. A call that follows one which appended nothing attempts the
    /// same turn. `None` for a [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
}

/// Telemetry: the model terminal is sending a request to the provider. A middleware that retries
/// runs the terminal again, so a new attempt within one call means the deltas streamed since the
/// call's previous attempt were discarded. A middleware that answers without calling the
/// provider, such as a cache hit, makes no attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingDelta {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent.
    pub call: u64,
    /// The streamed reasoning text.
    pub text: String,
}

/// Telemetry: a piece of streamed model text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Whether `usage` was counted before, so that it is not added to what has been used: the
    /// message is a reply that a session had returned and
    /// [`Session::append_reply`](crate::Session::append_reply) appended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub counted: bool,
}

/// Durable: an interrupt stopped the agent's work, which a session call or a wait then reports
/// ([`Error::Interrupted`](crate::Error::Interrupted)). It is journaled together with what the
/// interrupt left in the history, in one append and after it: the `cancelled` results of the tool
/// calls it stopped, the reply it cut off, and its note. A resumed agent with nothing appended
/// after it reads as interrupted ([`Session::is_interrupted`](crate::Session::is_interrupted)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInterrupted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// Whether the message appended just before this event is the interrupt's note.
    pub note: bool,
}

/// Durable: a tool call waits, in [`Cx::parked`](crate::Cx::parked), for something outside its
/// agent before it does what it guards. If the agent keeps parked calls
/// ([`Agent::keep_parked_calls`](crate::Agent::keep_parked_calls)) and its run ends without a
/// [`ToolCallUnparked`] or a result for the call, a resumed agent runs the call again rather than
/// recovering it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallParked {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The tool use the call answers.
    pub tool_use: String,
}

/// Durable: a parked tool call no longer waits. What the wait guarded runs only after this, so from
/// here on the call may have taken effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallUnparked {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The tool use the call answers.
    pub tool_use: String,
}

/// Telemetry: a tool call started running through the tool chain, as [`Session::dispatch`]
/// runs one answering the model and [`Cx::invoke_tool`] runs one a tool, policy or middleware
/// makes. Every one ends with exactly one [`ToolCallCompleted`], but for a dispatched call whose
/// result is not appended: one whose agent's journal failed, or one that stays parked when the
/// agent stops ([`ToolCallParked`]). A dispatched call waiting for the concurrency limit has not
/// started; one the dispatch stops before it starts never does, and ends with only a
/// [`ToolCallCompleted`].
///
/// [`Session::dispatch`]: crate::Session::dispatch
/// [`Cx::invoke_tool`]: crate::Cx::invoke_tool
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallStarted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The call's id: the tool use it answers, or for an invoked call its
    /// [`ToolCallReq::id`](crate::middleware::ToolCallReq::id).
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub content: Content,
    /// Whether the result is an error.
    pub is_error: bool,
    /// Why the call failed, as in [`ToolResult::error_kind`](crate::ToolResult::error_kind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ToolErrorKind>,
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
        /// ([`ToolCallReq::id`](crate::middleware::ToolCallReq::id)), so calls nest into a tree;
        /// `None` when it was made outside a tool call, as by a policy or a model-call
        /// middleware.
        #[serde(rename = "parent")]
        parent_call: Option<String>,
    },
}

/// Durable: a model call succeeded. A [`Session::call`](crate::Session::call) journals it right
/// after its reply's [`MessageAppended`], in the same append; a
/// [`Session::sample`](crate::Session::sample) journals it alone, and appends no reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCallCompleted {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent, so journaled calls of different
    /// runs can share a number.
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn its reply made: the assistant
    /// messages appended over the agent's life, that reply included. `None` for a
    /// [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
    /// The attempt that made the reply, as in [`ModelAttemptStarted`]. `None` if none of the
    /// call's did, as when a middleware answered from a cache, and in journals written before it
    /// was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// The model that attempt requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Why the model stopped.
    pub stop: StopReason,
    /// Tokens the reply used. What the call's other attempts used is in their
    /// [`ModelAttemptDiscarded`].
    pub usage: Usage,
}

/// Durable: an attempt of a model call ended, and the call did not complete with its reply. It
/// failed, was stopped or was given up, or it replied and a middleware, or the end of the call, let
/// the reply go. The provider may have charged for it. Each attempt that
/// [`ModelAttemptStarted`] reported is the one a [`ModelCallCompleted`] names or has one of these,
/// unless a failed write or the end of the process came first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAttemptDiscarded {
    /// The agent the event belongs to.
    pub agent: AgentId,
    /// The model call, numbered from 1 in each run of the agent. 0 for an attempt made outside
    /// one, by a middleware chain kept past its call.
    pub call: u64,
    /// For a [`Session::call`](crate::Session::call), the turn it attempts. `None` for a
    /// [`Session::sample`](crate::Session::sample).
    pub turn: Option<u32>,
    /// The attempt, as in [`ModelAttemptStarted`].
    pub attempt: u32,
    /// The model requested.
    pub model: String,
    /// Tokens the attempt used, as far as the provider had said.
    pub usage: Usage,
    /// The attempt ended before the provider had said all it used, so `usage` is a lower bound.
    /// False for one that replied, and for one the provider refused before it streamed anything.
    pub partial: bool,
    /// What went wrong; `None` if the attempt did not fail. As in [`AgentFinished::error`], it
    /// leaves out what the provider sent with the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The kind of `error`.
    #[serde(default, deserialize_with = "any_error_kind", skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ErrorKind>,
}

/// Telemetry: a model call failed or was cancelled, and appended nothing, except an interrupted
/// [`Session::call`](crate::Session::call)'s cut-off reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
///
/// It belongs to the run of the agent that took the inbox. If none did, it belongs to no run: a
/// resume or [`abandon`](crate::Harness::abandon) that failed, or a reservation that was dropped,
/// leaves such an event alone, with no [`AgentSpawned`] before it, also after the
/// [`AgentFinished`] of an earlier run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// The features an event may name under `needs` that this build has.
const FEATURES: &[&str] = &[];

/// An event this build cannot read: its tag is one the build does not know, or it
/// [needs](Self::needs) a feature the build lacks. It serializes back to the JSON it was read from,
/// with its tag first and its other fields in their original order. It is durable.
///
/// An event may name, in an array of strings under `needs`, the features a build must have for the
/// agent to go on correctly. A build that lacks one reads the event as this, whatever its tag, and
/// refuses to resume or abandon the agent. An unknown event that needs nothing is skipped instead.
/// A resume starts at the newest context checkpoint, so a checkpoint names whatever is still needed
/// of the records before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownEvent {
    pub(crate) agent: Option<AgentId>,
    tag: String,
    data: Map<String, Value>,
    needs: Vec<String>,
}

impl UnknownEvent {
    /// `data` is the event's JSON object without its tag.
    pub(crate) fn new(tag: String, data: Map<String, Value>) -> Result<Self, String> {
        let agent = data.get("agent").cloned().unwrap_or(Value::Null);
        let agent =
            serde_json::from_value(agent).map_err(|e| format!("event `{tag}`: agent: {e}"))?;
        let needs = missing_features(&data).map_err(|e| format!("event `{tag}`: {e}"))?;
        Ok(Self { agent, tag, data, needs })
    }

    /// The event's original tag.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The event's fields, excluding its tag.
    pub fn data(&self) -> &Map<String, Value> {
        &self.data
    }

    /// The features the event needs that this build lacks. Its agent cannot be resumed or abandoned
    /// by this build unless this is empty.
    pub fn needs(&self) -> &[String] {
        &self.needs
    }
}

/// The features the event with fields `data` needs and this build lacks.
pub(crate) fn missing_features(data: &Map<String, Value>) -> Result<Vec<String>, String> {
    let Some(needs) = data.get("needs") else { return Ok(Vec::new()) };
    let mut needs = Vec::<String>::deserialize(needs).map_err(|e| format!("needs: {e}"))?;
    needs.retain(|feature| !FEATURES.contains(&feature.as_str()));
    Ok(needs)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_done_if_it_has_a_message_and_stopped_if_only_a_cause() {
        let (done, shut_down) = (Arc::new(Message::assistant("ok")), Some(CancelCause::ShutDown));
        let failure = |kind| RunFailure { error: "no".into(), kind: Some(kind) };
        let (other, journal) = (Some(ErrorKind::Other), Some(ErrorKind::Journal));
        for (message, error_kind, cancel_cause, end) in [
            (Some(done.clone()), None, None, RunEnd::Done(done.clone())),
            (Some(done.clone()), None, shut_down, RunEnd::Done(done)),
            (None, other.clone(), shut_down, RunEnd::Stopped(CancelCause::ShutDown)),
            (None, journal.clone(), shut_down, RunEnd::Stopped(CancelCause::ShutDown)),
            (None, other, None, RunEnd::Failed(failure(ErrorKind::Other))),
            (None, journal, None, RunEnd::Lost(failure(ErrorKind::Journal))),
        ] {
            let error = error_kind.is_some().then(|| "no".to_owned());
            let agent = AgentId::new();
            let finished = AgentFinished { agent, message, error, error_kind, cancel_cause };
            assert_eq!(finished.end(), end);
        }
    }
}
