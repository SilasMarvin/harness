use std::sync::Arc;

use async_trait::async_trait;

use crate::content::Message;
use crate::error::Result;
use crate::mailbox::Signal;
use crate::provider::StopReason;
use crate::session::Session;

/// A policy drives a `Session`. The two reference policies are `Chat` (single-shot
/// request/response, optionally looping on tool calls) and `Service` (mailbox-driven,
/// idle until peers deliver).
#[async_trait]
pub trait Policy: Send + Sync {
    async fn run(&self, session: Session) -> Result<Arc<Message>>;
}

async fn run_turn_until_end_turn(session: &mut Session) -> Result<()> {
    loop {
        let outcome = session.call(session.build_request()).await?;
        match outcome.stop {
            StopReason::EndTurn => return Ok(()),
            StopReason::ToolUse => session.dispatch(outcome.tool_uses).await?,
        }
    }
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

/// Mailbox-driven policy that loops on tool calls within a turn. Each
/// `Deliver` becomes a user message; the agent then runs a full
/// turn (call → dispatch on `ToolUse` → re-call → …) until the model
/// produces `EndTurn`, then waits for the next signal. Exits on
/// `Interrupt` or when the inbox closes.
///
/// Differs from [`Service`] (which dispatches tool calls but does
/// not re-call the model with the tool results) and from
/// [`Collaborative`] (which exits the outer loop on `EndTurn`).
/// `Interactive` is the right default for chat-style frontends that
/// want multi-turn conversations with tool support.
pub struct Interactive;

#[async_trait]
impl Policy for Interactive {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        while let Some(signal) = session.next_signal().await {
            match signal {
                Signal::Deliver(d) => {
                    session.push(Message { role: crate::content::Role::USER, content: d.content });
                    run_turn_until_end_turn(&mut session).await?;
                }
                Signal::Interrupt => break,
            }
        }
        Ok(session.last_assistant().unwrap_or_else(|| Arc::new(Message::assistant(""))))
    }
}

/// Mailbox-driven policy for multi-agent conversations. Each
/// iteration: drain any pending signals non-blocking (they
/// become user messages in the history), call the model, dispatch
/// any tool calls. The agent does NOT block waiting for a signal
/// — it does work, and signals get folded into the conversation
/// as they arrive. The loop exits when the model produces
/// EndTurn, when [`exit_on_tool`] is dispatched (if set), or when
/// an `Interrupt` signal is received.
///
/// Use [`exit_on_tool`] for 'the agent signals it's done by
/// dispatching a specific tool' (e.g. `finish_review`). Leave
/// `None` for an open-ended policy that runs until interrupted.
pub struct Collaborative {
    /// If set, the policy exits as soon as a tool call with this
    /// name is dispatched.
    pub exit_on_tool: Option<String>,
}

impl Collaborative {
    pub fn new() -> Self {
        Self { exit_on_tool: None }
    }

    pub fn exit_on_tool(mut self, name: impl Into<String>) -> Self {
        self.exit_on_tool = Some(name.into());
        self
    }
}

impl Default for Collaborative {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Policy for Collaborative {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        loop {
            // Drain pending signals. `Deliver` becomes a user
            // message in history; `Interrupt` exits the loop. Tools
            // that want to block on the next inbound `Deliver` do
            // so themselves via `cx.inbox().wait_for(...)` and let
            // the `Deliver` stay in the inbox for the next drain.
            while let Some(signal) = session.try_signal() {
                match signal {
                    Signal::Deliver(d) => {
                        session
                            .push(Message { role: crate::content::Role::USER, content: d.content });
                    }
                    Signal::Interrupt => break,
                }
            }

            let outcome = session.call(session.build_request().force_tool_call()).await?;

            match outcome.stop {
                crate::provider::StopReason::EndTurn => break,
                crate::provider::StopReason::ToolUse => {
                    let completed = self
                        .exit_on_tool
                        .as_deref()
                        .is_some_and(|name| outcome.tool_uses.iter().any(|tu| tu.name == name));
                    session.dispatch(outcome.tool_uses).await?;
                    if completed {
                        break;
                    }
                }
            }
        }
        Ok(session.last_assistant().unwrap_or_else(|| Arc::new(Message::assistant(""))))
    }
}
