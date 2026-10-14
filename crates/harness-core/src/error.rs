use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::id::AgentId;
use crate::provider::ProviderError;
use crate::provider::StopReason;
use crate::tool::ToolValue;

/// Every error harness-core and its extensions report. Cheap to clone.
#[derive(Clone, Debug, Error)]
pub enum Error {
    /// The agent was cancelled.
    #[error("cancelled")]
    Cancelled,

    /// The agent was interrupted ([`AgentHandle::interrupt`](crate::AgentHandle::interrupt)):
    /// the session call that failed with it ended without finishing its work. What the agent does
    /// next is up to its policy.
    #[error("interrupted by request")]
    Interrupted,

    /// For middleware and policies that enforce resource limits: `spent` of `limit` reached its
    /// `max`.
    #[error("budget exceeded: {}", exceeded(*limit, *max, *spent))]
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
    Provider(ProviderError),

    /// For policies: the model stopped for a reason the policy does not handle.
    #[error("unexpected stop reason: {0}")]
    UnexpectedStop(StopReason),

    /// For policies: the policy cannot continue. The message says why.
    #[error("policy error: {0}")]
    Policy(String),

    /// A spawn request that cannot be carried out as configured.
    #[error("invalid spawn: {0}")]
    InvalidSpawn(String),

    /// Tools that cannot form a [`ToolSet`](crate::ToolSet): two share a name, or one takes
    /// input that is not a JSON object.
    #[error("invalid tools: {0}")]
    InvalidTools(String),

    /// The harness has been shut down: it accepts no new agents, and an agent it stopped
    /// finishes with this error.
    #[error("the harness is shut down")]
    ShutDown,

    /// The history ends with tool uses that have no results, so it is not valid provider input.
    /// Holds their ids. Answer them with [`Session::dispatch`](crate::Session::dispatch).
    #[error("tool uses {0:?} have no results; dispatch them first")]
    UnansweredToolUses(Vec<String>),

    /// Bytes given as an image are not a PNG, JPEG, GIF or WebP image.
    #[error("not a PNG, JPEG, GIF or WebP image")]
    UnsupportedImage,

    /// A journal read or write failed.
    #[error("journal error: {0}")]
    Journal(String),

    /// The agent's task panicked or could not be joined.
    #[error("agent task failed: {0}")]
    Join(String),

    /// This agent's or endpoint's own inbox is closed: it accepts no more deliveries, or it is
    /// closed and drained. Also returned for anything this agent tries after it has finished,
    /// and by an [`Events`](crate::Events) subscription that has ended and is drained.
    #[error("closed")]
    Closed,

    /// No agent or [`Endpoint`](crate::Endpoint) with this id is accepting deliveries: it never
    /// existed, has finished, or its inbox is closed. Resuming or abandoning an id the journal
    /// holds nothing for fails with it too.
    #[error("no route to agent {0}")]
    UnknownAgent(AgentId),

    /// An agent with this id is already running, or a mailbox reserves it.
    #[error("agent {0} is already registered")]
    DuplicateAgent(AgentId),

    /// The agent's last `AgentSpawned` in the journal has an `AgentFinished` after it.
    #[error("agent {0} has already finished")]
    AlreadyFinished(AgentId),

    /// Replying to a delivery whose sender did not ask for a reply.
    #[error("delivery has no reply_to")]
    NoReplyTo,

    /// A request's recipient stopped (finished, failed, or was cancelled) without replying.
    #[error("agent {0} stopped without replying")]
    NoReply(AgentId),

    /// A request's recipient answered with an error
    /// ([`Cx::reply_error`](crate::Cx::reply_error)); holds its message.
    #[error("the recipient replied with an error: {0}")]
    ErrorReply(String),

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
    Io(Arc<std::io::Error>),

    /// For extensions (journals, tools) doing JSON (de)serialization.
    #[error("serde error: {0}")]
    Serde(Arc<serde_json::Error>),
}

/// `agents` as `a -> b -> a`.
fn cycle(agents: &[AgentId]) -> String {
    let ids = agents.iter().chain(agents.first()).map(AgentId::to_string);
    ids.collect::<Vec<_>>().join(" -> ")
}

/// A resource limit named by [`Error::BudgetExceeded`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    /// Depth in the agent tree; a root agent has depth 1.
    Depth,
    /// Agents live in the runtime at once.
    Live,
    /// Tokens spent on model calls.
    Tokens,
    /// Model calls.
    Turns,
}

impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Limit::Depth => "depth",
            Limit::Live => "live",
            Limit::Tokens => "tokens",
            Limit::Turns => "turns",
        })
    }
}

/// What a [`Error::BudgetExceeded`] says about its limit, in that limit's terms.
fn exceeded(limit: Limit, max: u64, spent: u64) -> String {
    match limit {
        Limit::Depth => format!("depth limit is {max}, and the agent would be at depth {spent}"),
        Limit::Live => format!("live limit is {max}, and the spawn would make {spent} agents live"),
        Limit::Tokens | Limit::Turns => format!("{limit} limit is {max}, spent {spent}"),
    }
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

/// How a tool call failed: the tool failed, and says so to the model, or the call was stopped.
#[derive(Clone, Debug)]
pub enum ToolError {
    /// The tool failed. The model sees this value as the call's error result, and a program that
    /// made the call receives it as the error's `value`.
    Failed(ToolValue),
    /// The call was stopped before it finished. If its agent was cancelled or the harness shut
    /// down, the call gets the result the stop writes; otherwise the model sees what stopped it.
    Stopped(Stop),
}

/// What stopped an agent or a tool call: a cancel, its parent finishing, or a shutdown. An agent
/// reads its own with [`Cx::cancel_cause`](crate::Cx::cancel_cause).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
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
    /// [`Error`](enum@Error) with `?` instead, which keeps a cancellation a stop.
    pub fn message(text: impl std::fmt::Display) -> Self {
        ToolError::Failed(ToolValue::text(text.to_string()))
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::Failed(value) => value.fmt(f),
            ToolError::Stopped(stop) => Error::from(*stop).fmt(f),
        }
    }
}

impl std::error::Error for ToolError {}

/// A cancellation or shutdown stops the call; any other error fails it with its message. A
/// journal failure needs nothing more: the agent's writer keeps it, refuses every later write, and
/// the agent finishes with it.
impl From<Error> for ToolError {
    fn from(e: Error) -> Self {
        match e {
            Error::Cancelled => ToolError::Stopped(Stop::Cancelled),
            Error::ShutDown => ToolError::Stopped(Stop::ShutDown),
            e => ToolError::message(e.to_string()),
        }
    }
}

impl From<Stop> for Error {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Cancelled | Stop::ParentFinished => Error::Cancelled,
            Stop::ShutDown => Error::ShutDown,
        }
    }
}
