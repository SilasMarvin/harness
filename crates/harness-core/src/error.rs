use std::borrow::Cow;
use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::id::AgentId;
use crate::open_name;
use crate::open_name::OpenName;
use crate::provider::ProviderError;
use crate::provider::ProviderErrorKind;
use crate::provider::StopReason;
use crate::tool::ToolValue;

/// Every error harness-core and its extensions report. Cheap to clone. One that wraps another error
/// gives it as its [`source`](std::error::Error::source), as the type its variant holds: an
/// `Arc<std::io::Error>` for [`Io`](Self::Io).
#[derive(Clone, Debug, Error)]
pub enum Error {
    /// The agent was cancelled.
    #[error("cancelled")]
    Cancelled,

    /// The agent was interrupted ([`AgentHandle::interrupt`](crate::AgentHandle::interrupt)):
    /// the session call or wait that failed with it ended without finishing its work. The interrupt
    /// is journaled ([`AgentInterrupted`](crate::event::AgentInterrupted)) by then. What the agent
    /// does next is up to its policy.
    #[error("interrupted by request")]
    Interrupted,

    /// For middleware and policies that enforce resource limits: `spent` of `limit` reached its
    /// `max`.
    #[error("budget exceeded: {limit} limit is {max}, spent {spent}")]
    BudgetExceeded {
        /// The limit exceeded.
        limit: Limit,
        /// The configured maximum.
        max: u64,
        /// What was spent, or would have been, when the limit was hit.
        spent: u64,
    },

    /// The provider failed the model call.
    #[error("provider error: {0}")]
    Provider(#[source] ProviderError),

    /// For policies: the model stopped for a reason the policy does not handle.
    #[error("unexpected stop reason: {0}")]
    UnexpectedStop(StopReason),

    /// The operation cannot continue or answer: raised by core, middleware, policies, and code
    /// answering a request. The message says why.
    #[error("{0}")]
    Failed(String),

    /// A failure of a kind that the application or an extension defines, for programs to tell apart
    /// where the message alone would not do: an agent that finishes with it journals the kind.
    #[error("{message}")]
    Custom {
        /// The name of the kind, as it is journaled. Another crate's errors share the namespace,
        /// so prefix it, as in `"my_app.queue_unavailable"`.
        kind: String,
        /// What went wrong.
        message: String,
    },

    /// A spawn request that cannot be carried out as configured.
    #[error("invalid spawn: {0}")]
    InvalidSpawn(String),

    /// Tools that cannot form a [`ToolSet`](crate::ToolSet): two share a name, or one takes
    /// input that is not a JSON object.
    #[error("invalid tools: {0}")]
    InvalidTools(String),

    /// The harness has been shut down: it accepts no new agents, and an agent it stopped
    /// finishes with this error. A middleware chain that fails with the shutdown of another
    /// harness, or with the [`Cancelled`](Self::Cancelled), [`Interrupted`](Self::Interrupted),
    /// [`Journal`](Self::Journal) or [`HeldElsewhere`](Self::HeldElsewhere) of another agent, fails
    /// its call or spawn with [`Failed`](Self::Failed).
    #[error("the harness is shut down")]
    ShutDown,

    /// The history that [`Session::checkpoint_context`](crate::Session::checkpoint_context) was to
    /// replace has changed since the session showed it: an operation dropped earlier can still
    /// append to it, and so can an interrupt that a wait through a [`Cx`](crate::Cx) reports.
    /// Nothing was journaled, and [`Session::history`](crate::Session::history) shows the change.
    #[error("the history has changed since the replacement was made from it; make it again")]
    StaleCheckpoint,

    /// The history, or one that was to replace it, ends with tool uses that have no results, so it
    /// is not valid provider input. Holds their ids. Answer those of the history with
    /// [`Session::dispatch`](crate::Session::dispatch).
    #[error("tool uses {0:?} have no results; dispatch them first")]
    UnansweredToolUses(Vec<String>),

    /// Bytes given as an image are not a PNG, JPEG, GIF or WebP image.
    #[error("not a PNG, JPEG, GIF or WebP image")]
    UnsupportedImage,

    /// A journal read or write failed.
    ///
    /// A policy may return it for a store of its own that it cannot go on without, such as the one
    /// it takes its input from: like the journal's, such a failure says nothing of the agent's
    /// work. The run then ends [`Lost`](crate::RunEnd::Lost) and
    /// [has work left](crate::RunEnd::has_work_left), and an agent whose call ran this one with
    /// [`Cx::call_agent`](crate::Cx::call_agent) is lost with it. Each resume journals its start
    /// and its end, so wait between tries while only that store is down. What a tool fails with is
    /// the call's result, whatever its kind.
    #[error("journal error: {0}")]
    Journal(String),

    /// The journal refused a write for this agent, and appended nothing, because the agent belongs
    /// to another runtime that shares the journal. An agent that was running here and finishes with
    /// this about itself has been resumed or abandoned there; a resume or an abandon that fails
    /// with it found the agent running there. Unlike after a [`Journal`](Self::Journal) error,
    /// resuming the agent here would at best take it from that runtime.
    ///
    /// Which of the two a journal does is its own to say. One that no other runtime can share never
    /// returns it.
    #[error("agent {0} belongs to another runtime that shares the journal")]
    HeldElsewhere(AgentId),

    /// The agent's task panicked or could not be joined.
    #[error("agent task failed: {0}")]
    AgentTaskFailed(String),

    /// This agent's or endpoint's own inbox is closed: it accepts no more deliveries, or it is
    /// closed and drained. Also returned by an [`Events`](crate::Events) subscription that has
    /// ended and is drained.
    ///
    /// Once this agent has finished, its [`Cx`](crate::Cx) also returns it from
    /// [`record`](crate::Cx::record), [`emit`](crate::Cx::emit),
    /// [`request`](crate::Cx::request) and
    /// [`wait_for_delivery`](crate::Cx::wait_for_delivery). The `Cx` still
    /// [sends](crate::Cx::send), reserves inboxes and spawns
    /// [`Detached`](crate::Lifetime::Detached) agents. An
    /// [`invoke_tool`](crate::Cx::invoke_tool) and a spawn under the agent fail as after a cancel,
    /// and closing the inbox of this agent, cancelling or interrupting it fails with
    /// [`Unreachable`](Self::Unreachable), as for anyone.
    #[error("closed")]
    Closed,

    /// No agent or [`Endpoint`](crate::Endpoint) with this id is accepting deliveries: it never
    /// existed, has finished, or its inbox is closed.
    #[error("no route to agent {0}")]
    Unreachable(AgentId),

    /// An agent with this id is already running, or an inbox reservation holds it.
    #[error("agent {0} is already registered")]
    DuplicateAgent(AgentId),

    /// A new agent cannot be spawned at this id: the journal already holds records of it, from
    /// this runtime, an earlier one, or another process sharing the journal. Resume it with
    /// [`Harness::resume`](crate::Harness::resume) instead, if it is open.
    #[error("the journal already holds agent {0}")]
    AlreadyJournaled(AgentId),

    /// The agent changed in the journal after a resume read it: another runtime sharing the
    /// journal wrote to it or removed it. The resume journaled nothing. Resume the agent again to
    /// read its current records.
    #[error("agent {0} changed in the journal while it was being resumed; resume it again")]
    StaleResume(AgentId),

    /// The journal holds nothing for this id, so it cannot be resumed, abandoned, or removed.
    #[error("the journal holds nothing for agent {0}")]
    NotJournaled(AgentId),

    /// The agent has no [work left](crate::LastRun::has_work_left), so there is nothing to abandon.
    #[error("agent {0} has already finished")]
    AlreadyFinished(AgentId),

    /// Replying to a delivery whose sender did not ask for a reply.
    #[error("delivery is not a request")]
    NotARequest,

    /// A request's recipient stopped (finished, failed, or was cancelled) without replying, or
    /// dropped the request, every clone of its [`Delivery`](crate::Delivery), without answering it.
    #[error("agent {0} stopped without replying")]
    NoReply(AgentId),

    /// A request's recipient answered with an error
    /// ([`Cx::reply_error`](crate::Cx::reply_error)); holds it. The error is the recipient's, not
    /// this agent's: `ErrorReply(Cancelled)` means the work answering the request was cancelled,
    /// while this agent's own cancel is a bare [`Error::Cancelled`]. A recipient that answers with
    /// an `ErrorReply` it received passes it on as it is.
    #[error("the recipient replied with an error: {0}")]
    ErrorReply(#[source] Arc<Error>),

    /// The recipient dropped the request without handling it
    /// ([`Session::discard`](crate::Session::discard)). A request receives it inside
    /// [`Error::ErrorReply`].
    #[error("the recipient discarded the request")]
    Discarded,

    /// [`Cx::request`](crate::Cx::request) was addressed to the requesting agent.
    #[error("an agent cannot request a reply from itself")]
    RequestToSelf,

    /// A [`Cx::request`](crate::Cx::request) would close a cycle of agents each waiting on a
    /// request to the next; holds them, the requester first. An agent waits on another from when
    /// a `Cx::request` it made to it, on the task of its policy or of one of its tool calls, is
    /// queued until that request completes or is dropped; requests made on other tasks and an
    /// [`Endpoint`](crate::Endpoint)'s requests never count.
    #[error("the request would close a cycle of agents waiting on each other: {}", cycle(.0))]
    RequestCycle(Vec<AgentId>),

    /// A request's timeout expired before its reply arrived.
    #[error("timed out")]
    TimedOut,

    /// A reply reached nobody: the requester stopped waiting (it timed out, was cancelled, or
    /// finished) before the reply arrived.
    #[error("the request was withdrawn before the reply arrived")]
    RequestWithdrawn,

    /// For extensions (journals, tools) doing I/O.
    #[error("io error: {0}")]
    Io(#[source] Arc<std::io::Error>),

    /// For extensions (journals, tools) doing JSON (de)serialization.
    #[error("serde error: {0}")]
    Serde(#[source] Arc<serde_json::Error>),
}

impl Error {
    /// What kind of error it is, as an agent that finishes with it journals.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Error::Provider(error) => ErrorKind::Provider(error.kind),
            Error::Cancelled => ErrorKind::Cancelled,
            Error::Interrupted => ErrorKind::Interrupted,
            Error::ShutDown => ErrorKind::ShutDown,
            Error::BudgetExceeded { .. } => ErrorKind::BudgetExceeded,
            Error::UnexpectedStop(_) => ErrorKind::UnexpectedStop,
            Error::Journal(_) | Error::HeldElsewhere(_) => ErrorKind::Journal,
            Error::Custom { kind, .. } => ErrorKind::Custom(kind.clone()),
            _ => ErrorKind::Other,
        }
    }

    /// Whether it says that an agent was stopped or interrupted, or that a write for it failed.
    /// Core learns that of an agent from the agent itself, so where a middleware chain fails
    /// with one that is not so, it is another agent's or harness's.
    pub(crate) fn ends_agent(&self) -> bool {
        matches!(
            self,
            Error::Cancelled
                | Error::Interrupted
                | Error::ShutDown
                | Error::Journal(_)
                | Error::HeldElsewhere(_)
        )
    }

    /// The error of a middleware chain that failed with this. Such an error of another agent or
    /// harness is an [`Error::Failed`], so that nobody takes it for this one's.
    pub(crate) fn of_chain(self) -> Self {
        if !self.ends_agent() {
            return self;
        }
        Error::Failed(format!("the call failed with the error of another agent or harness: {self}"))
    }
}

/// The kind of an [`Error`](enum@Error) an agent finished with
/// ([`AgentFinished::error_kind`](crate::event::AgentFinished::error_kind)), by which a program
/// that did not see the error can decide whether to resume the agent. Serializes as its name in
/// snake case, and a [`Provider`](Self::Provider) as `{"provider": "rate_limited"}`. A
/// [`Custom`](Self::Custom) holding another variant's name, such as `journal`, serializes as
/// `{"other": "journal"}`, so every value reads back as itself.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// An [`Error::Provider`] of this kind. The same request may succeed later if the kind
    /// [is retryable](ProviderErrorKind::is_retryable).
    Provider(ProviderErrorKind),
    /// An [`Error::Cancelled`].
    Cancelled,
    /// An [`Error::Interrupted`] that the agent's policy returned.
    Interrupted,
    /// An [`Error::ShutDown`].
    ShutDown,
    /// An [`Error::BudgetExceeded`].
    BudgetExceeded,
    /// An [`Error::UnexpectedStop`].
    UnexpectedStop,
    /// An [`Error::Journal`] or an [`Error::HeldElsewhere`].
    Journal,
    /// Any other error, or a kind in a form this build does not know.
    Other,
    /// An [`Error::Custom`] of this kind, or a kind whose name this build does not know.
    #[serde(
        untagged,
        serialize_with = "open_name::serialize::<ErrorKind, _>",
        deserialize_with = "open_name::deserialize"
    )]
    Custom(String),
}

impl OpenName for ErrorKind {
    fn is_open(&self) -> bool {
        matches!(self, ErrorKind::Custom(_))
    }
}

/// Which resource limit an [`Error::BudgetExceeded`] reports.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    /// Agent depth ([`Lineage::depth`](crate::Lineage::depth)): `spent` is the depth the spawned
    /// agent would have.
    Depth,
    /// Agents live in the runtime at once
    /// ([`SpawnReq::live_agent_count`](crate::middleware::SpawnReq::live_agent_count)): `spent` is
    /// the count the spawn would make.
    LiveAgents,
    /// Model tokens: every input token, cached or not, plus output.
    Tokens,
    /// Completed turns over an agent's life ([`Cx::turn`](crate::Cx::turn)). Further input does
    /// not reset it.
    Turns,
    /// Model calls in one pass of a policy's turn loop. The next pass starts a fresh count.
    TurnsPerLoop,
    /// A limit that other middleware or a policy enforces, by name.
    Other(Cow<'static, str>),
}

impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Limit::Depth => "depth",
            Limit::LiveAgents => "live agents",
            Limit::Tokens => "tokens",
            Limit::Turns => "turns",
            Limit::TurnsPerLoop => "turns per loop",
            Limit::Other(name) => name,
        })
    }
}

/// `agents` as `a -> b -> a`.
fn cycle(agents: &[AgentId]) -> String {
    let ids = agents.iter().chain(agents.first()).map(AgentId::to_string);
    ids.collect::<Vec<_>>().join(" -> ")
}

impl From<ProviderError> for Error {
    fn from(e: ProviderError) -> Self {
        Error::Provider(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(Arc::new(e))
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Serde(Arc::new(e))
    }
}

/// `Result` with [`Error`](enum@Error), unless another error is given.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// How a tool call failed: the tool failed, and says so to the model, or the call was cancelled.
#[derive(Clone, Debug)]
pub enum ToolError {
    /// The tool failed.
    Failed {
        /// What the model sees as the call's error result, and a program that made the call
        /// receives as the error's `value`.
        value: Box<ToolValue>,
        /// Why, if it is worth telling apart; see [`of_kind`](Self::of_kind).
        kind: Option<ToolErrorKind>,
    },
    /// The call was cancelled before it finished. If its agent was cancelled or the harness shut
    /// down, the call gets the result the cancel writes; otherwise the model sees what cancelled
    /// it.
    Cancelled(CancelCause),
}

/// Why a tool call has an error for its result, in [`ToolResult::error_kind`]. Serializes as its
/// name in snake case; an [`Other`](Self::Other) holding another variant's name, such as
/// `cancelled`, serializes as `{"other": "cancelled"}`, so every value reads back as itself.
///
/// [`ToolResult::error_kind`]: crate::ToolResult::error_kind
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorKind {
    /// The call was stopped, or never started, because its agent was cancelled or interrupted or
    /// its policy left it. One that had started may have taken effect.
    Cancelled,
    /// The process stopped while the call was open, and it may or may not have taken effect.
    UnknownOutcome,
    /// The agent has no tool of that name.
    UnknownTool,
    /// The tool does not accept the input, and did nothing.
    InvalidInput,
    /// A reason of the application's own, or one this build does not know.
    #[serde(
        untagged,
        serialize_with = "open_name::serialize::<ToolErrorKind, _>",
        deserialize_with = "open_name::deserialize"
    )]
    Other(String),
}

impl OpenName for ToolErrorKind {
    fn is_open(&self) -> bool {
        matches!(self, ToolErrorKind::Other(_))
    }
}

/// What stopped an agent or a tool call: a cancel, its parent finishing, or a shutdown. An agent
/// reads its own with [`Cx::cancel_cause`](crate::Cx::cancel_cause).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelCause {
    /// The agent or one of its ancestors was cancelled, or, for a tool call, the call the tool
    /// ran under.
    Cancelled,
    /// The sub-agent's parent finished: sub-agents never outlive their parent. The sub-agent
    /// finishes with [`Error::Cancelled`].
    ParentFinished,
    /// The harness shut down. An agent it stops finishes with [`Error::ShutDown`] rather than
    /// [`Error::Cancelled`].
    ShutDown,
}

impl ToolError {
    /// A failure the model sees as `text`, such as an error's message. Convert a harness
    /// [`Error`](enum@Error) with `?` instead, which keeps a cancellation a cancellation.
    pub fn message(text: impl std::fmt::Display) -> Self {
        Self::failed(ToolValue::text(text.to_string()))
    }

    /// A failure the model sees as `value`.
    pub fn failed(value: ToolValue) -> Self {
        ToolError::Failed { value: Box::new(value), kind: None }
    }

    /// This failure, with `kind` for a program to read. A [`Cancelled`](Self::Cancelled) stays as
    /// it is.
    pub fn of_kind(self, kind: ToolErrorKind) -> Self {
        match self {
            ToolError::Failed { value, .. } => ToolError::Failed { value, kind: Some(kind) },
            cancelled @ ToolError::Cancelled(_) => cancelled,
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::Failed { value, .. } => value.fmt(f),
            ToolError::Cancelled(cause) => Error::from(*cause).fmt(f),
        }
    }
}

impl std::error::Error for ToolError {}

/// A cancellation or shutdown cancels the call; any other error fails it with its message. A
/// journal failure needs nothing more: the agent's writer keeps it, refuses every later write, and
/// the agent finishes with it. An [`Error::ErrorReply`] fails the call whatever it holds: a
/// recipient's cancel is not this call's.
impl From<Error> for ToolError {
    fn from(e: Error) -> Self {
        match e {
            Error::Cancelled => ToolError::Cancelled(CancelCause::Cancelled),
            Error::ShutDown => ToolError::Cancelled(CancelCause::ShutDown),
            e => ToolError::message(e.to_string()),
        }
    }
}

impl From<CancelCause> for Error {
    fn from(cause: CancelCause) -> Self {
        match cause {
            CancelCause::Cancelled | CancelCause::ParentFinished => Error::Cancelled,
            CancelCause::ShutDown => Error::ShutDown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_display_as_journaled_finish_errors_name_them() {
        let shown = |limit: Limit| Error::BudgetExceeded { limit, max: 2, spent: 3 }.to_string();
        assert_eq!(shown(Limit::Depth), "budget exceeded: depth limit is 2, spent 3");
        assert_eq!(shown(Limit::LiveAgents), "budget exceeded: live agents limit is 2, spent 3");
        assert_eq!(shown(Limit::Tokens), "budget exceeded: tokens limit is 2, spent 3");
        assert_eq!(shown(Limit::Turns), "budget exceeded: turns limit is 2, spent 3");
        assert_eq!(
            shown(Limit::TurnsPerLoop),
            "budget exceeded: turns per loop limit is 2, spent 3"
        );
        assert_eq!(shown(Limit::Other("cost".into())), "budget exceeded: cost limit is 2, spent 3");
    }

    #[test]
    fn a_failure_displays_as_its_message() {
        assert_eq!(Error::Failed("summary is empty".into()).to_string(), "summary is empty");
    }

    #[test]
    fn an_error_that_wraps_another_gives_it_as_its_source() {
        let source = |error: &Error| std::error::Error::source(error).map(ToString::to_string);
        let io = Error::from(std::io::Error::other("disk"));
        let json = serde_json::from_str::<u8>("x").unwrap_err();
        assert_eq!(source(&json.into()), Some("expected value at line 1 column 1".into()));
        assert_eq!(source(&ProviderError::stream("cut").into()), Some("Stream: cut".into()));
        assert_eq!(source(&Error::ErrorReply(Arc::new(io.clone()))), Some("io error: disk".into()));
        assert_eq!(source(&Error::Failed("no".into())), None);
        let cause = std::error::Error::source(&io).unwrap();
        assert_eq!(cause.downcast_ref::<Arc<std::io::Error>>().unwrap().to_string(), "disk");
    }

    #[test]
    fn a_recipients_cancel_fails_a_tool_call_rather_than_cancelling_it() {
        let error = ToolError::from(Error::ErrorReply(Arc::new(Error::Cancelled)));
        assert!(matches!(error, ToolError::Failed { .. }), "{error:?}");
        assert_eq!(error.to_string(), "the recipient replied with an error: cancelled");
    }
}
