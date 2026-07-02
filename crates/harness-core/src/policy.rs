use std::sync::Arc;

use async_trait::async_trait;

use crate::content::Message;
use crate::error::Result;
use crate::mailbox::Signal;
use crate::session::Session;

/// A policy drives a `Session`. The two reference policies are `Chat` (single-shot
/// request/response, optionally looping on tool calls) and `Service` (mailbox-driven,
/// idle until peers deliver).
#[async_trait]
pub trait Policy: Send + Sync {
    async fn run(&self, session: Session) -> Result<Arc<Message>>;
}

pub struct Chat;

#[async_trait]
impl Policy for Chat {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        loop {
            let req = session.build_request();
            let outcome = session.call(req).await?;
            match outcome.stop {
                crate::provider::StopReason::EndTurn => return Ok(outcome.message),
                crate::provider::StopReason::ToolUse => {
                    session.dispatch(outcome.tool_uses).await?;
                }
            }
        }
    }
}

pub struct Service;

#[async_trait]
impl Policy for Service {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        while let Some(signal) = session.next_signal().await {
            match signal {
                Signal::Deliver(d) => {
                    session.push(Message { role: crate::content::Role::USER, content: d.content });
                    let req = session.build_request();
                    let outcome = session.call(req).await?;
                    if matches!(outcome.stop, crate::provider::StopReason::ToolUse) {
                        session.dispatch(outcome.tool_uses).await?;
                    }
                }
                Signal::Interrupt => {
                    return Ok(session
                        .last_assistant()
                        .unwrap_or_else(|| Arc::new(Message::assistant(""))));
                }
            }
        }
        Ok(session.last_assistant().unwrap_or_else(|| Arc::new(Message::assistant(""))))
    }
}
