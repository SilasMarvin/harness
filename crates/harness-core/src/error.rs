use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::id::AgentId;
use crate::provider::ProviderError;
use crate::provider::StopReason;

/// Every error harness-core and its extensions report. Cheap to clone.
#[derive(Clone, Debug, Error)]
pub enum Error {
    /// The agent was cancelled.
    #[error("cancelled")]
    Cancelled,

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

    /// The harness has been shut down: it accepts no new agents, and an agent it stopped
    /// finishes with this error.
    #[error("the harness is shut down")]
    ShutDown,

    /// The history ends with tool uses that have no results, so it is not valid provider input.
    /// Holds their ids. Answer them with [`Session::dispatch`](crate::Session::dispatch).
    #[error("tool uses {0:?} have no results; dispatch them first")]
    UnansweredToolUses(Vec<String>),

    /// [`Cx::emit`](crate::Cx::emit) or [`Cx::record`](crate::Cx::record) was given an event it
    /// does not accept.
    #[error("invalid event: {0}")]
    InvalidEvent(String),

    /// A journal read or write failed.
    #[error("journal error: {0}")]
    Journal(String),

    /// The agent's task panicked or could not be joined.
    #[error("agent task failed: {0}")]
    Join(String),

    /// This agent's own inbox is closed: it accepts no more signals, or it closed while the agent
    /// waited for one. Also returned for anything this agent tries after it has finished.
    #[error("mailbox closed")]
    Closed,

    /// No agent or [`Endpoint`](crate::Endpoint) with this id is accepting signals: it never
    /// existed, has finished, or has closed its inbox.
    #[error("no route to agent {0}")]
    UnknownAgent(AgentId),

    /// An agent with this id is already running, or a mailbox reserves it.
    #[error("agent {0} is already registered")]
    DuplicateAgent(AgentId),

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

    /// A request's timeout expired before its reply arrived.
    #[error("timed out")]
    TimedOut,

    /// A reply reached nobody: the requester stopped waiting (it timed out, was cancelled, or
    /// finished) before the reply arrived.
    #[error("the request was withdrawn before the reply arrived")]
    RequestWithdrawn,

    /// A tool call failed. The message alone is shown to the model as the tool's error result.
    #[error("tool error: {0}")]
    Tool(String),

    /// For extensions (journals, tools) doing I/O.
    #[error("io error: {0}")]
    Io(Arc<std::io::Error>),

    /// For extensions (journals, tools) doing JSON (de)serialization.
    #[error("serde error: {0}")]
    Serde(Arc<serde_json::Error>),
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

/// `Result` with [`Error`](enum@Error).
pub type Result<T> = std::result::Result<T, Error>;
