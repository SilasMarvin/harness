use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;

use crate::content::Message;
use crate::error::Result;
use crate::session::Session;

/// Drives a [`Session`]: decides when to call the model, when to wait for deliveries, and when the
/// agent is done.
#[async_trait]
pub trait Policy: Send + Sync {
    /// Run the agent to completion. The returned message is the agent's result, handed to
    /// [`AgentHandle::join`](crate::AgentHandle::join). The agent finishes when the outermost
    /// policy returns.
    ///
    /// Once the agent is cancelled ([`Cx::cancel_token`](crate::Cx::cancel_token)), return
    /// promptly: the call or agent that spawned it, and the runtime's shutdown, wait for it.
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>>;

    /// The name recorded in [`AgentSpawned::policy`](crate::event::AgentSpawned::policy), such as
    /// `Chat`. A policy wrapping another can include the inner one's name.
    fn name(&self) -> Cow<'static, str>;
}
