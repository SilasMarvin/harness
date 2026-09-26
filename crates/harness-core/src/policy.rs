use std::sync::Arc;

use async_trait::async_trait;

use crate::content::Message;
use crate::error::Result;
use crate::session::Session;

/// Drives a [`Session`]: decides when to call the model, when to wait for signals, and when the
/// agent is done.
#[async_trait]
pub trait Policy: Send + Sync {
    /// Run the agent to completion. The returned message is the agent's result, handed to
    /// [`AgentHandle::join`](crate::AgentHandle::join).
    async fn run(&self, session: Session) -> Result<Arc<Message>>;
}
