use thiserror::Error;

use crate::id::AgentId;
use crate::provider::ProviderError;
use crate::provider::StopReason;

/// Every error harness-core and its extensions report.
#[derive(Debug, Error)]
pub enum Error {
    /// The agent was cancelled.
    #[error("cancelled")]
    Cancelled,

    /// For middleware that enforces resource limits. Names the limit exceeded.
    #[error("budget exceeded: {0}")]
    BudgetExceeded(String),

    /// The provider failed the model call.
    #[error("provider error: {0}")]
    Provider(ProviderError),

    /// For policies: the model stopped for a reason the policy does not handle.
    #[error("unexpected stop reason: {0}")]
    UnexpectedStop(StopReason),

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

    /// The inbox no longer accepts signals, or it closed while waiting for one; or the agent has
    /// finished and records no more events.
    #[error("mailbox closed")]
    Closed,

    /// The router has no route to this agent.
    #[error("no route to agent {0}")]
    UnknownAgent(AgentId),

    /// The router cannot reach the process holding this agent, for example across a network
    /// partition, or a request to it got no answer in time. The agent may still be running.
    #[error("agent {0} is unreachable")]
    Unreachable(AgentId),

    /// The router already has a route for this agent id.
    #[error("agent {0} is already registered")]
    DuplicateAgent(AgentId),

    /// Replying to a delivery whose sender did not ask for a reply.
    #[error("delivery has no reply_to")]
    NoReplyTo,

    /// A tool call failed. The message is shown to the model as the tool's error result.
    #[error("tool error: {0}")]
    Tool(String),

    /// For extensions (journals, tools) doing I/O.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// For extensions (journals, tools) doing JSON (de)serialization.
    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
}

impl From<ProviderError> for Error {
    fn from(e: ProviderError) -> Self {
        Error::Provider(e)
    }
}

/// `Result` with [`Error`](enum@Error).
pub type Result<T> = std::result::Result<T, Error>;
