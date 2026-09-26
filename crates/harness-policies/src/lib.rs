//! Reference policies for harness-core.
//!
//! - [`Chat`]: request/response. Calls the model, dispatches tool calls, and repeats until the
//!   model ends its turn.
//! - [`Service`]: mailbox-driven. Idles until a peer delivers a message, runs a full turn on it,
//!   then waits again.
//! - [`Collaborative`]: mailbox-aware worker for multi-agent conversations. Works continuously,
//!   folding delivered messages into history as they arrive.
//!
//! All three handle a model reply the same way. [`Session::step`] has already answered any tool
//! uses in it, whatever the stop reason. Then `MaxTokens`, `Refusal`, and `Other` fail with
//! [`Error::UnexpectedStop`]; a reply with tool uses continues so the model sees their results;
//! `Pause` calls the model again to resume; and `EndTurn` and `StopSequence` end the turn.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::Signal;
use harness_core::StopReason;

/// Calls the model and dispatches tool calls until the model ends its turn.
pub struct Chat;

#[async_trait]
impl Policy for Chat {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        run_until_end_turn(&mut session).await
    }
}

/// Ends on [`Signal::Interrupt`] or once its inbox closes. Cancelled while idle, it fails with
/// [`Error::Cancelled`].
pub struct Service;

#[async_trait]
impl Policy for Service {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        loop {
            match session.next_signal().await {
                Ok(Signal::Deliver(d)) => {
                    session.push(Message { role: Role::User, content: d.into_content() }).await?;
                    run_until_end_turn(&mut session).await?;
                }
                Ok(Signal::Interrupt) | Err(Error::Closed) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(last_assistant(&session))
    }
}

/// Mailbox-driven policy for multi-agent conversations. Each iteration drains
/// pending signals without blocking (deliveries become user messages), calls
/// the model with a forced tool call, and dispatches the resulting tool calls.
///
/// The policy ends when the model ends its turn, when an `Interrupt` is
/// drained, or, if [`exit_on_tool`](Self::exit_on_tool) is set, once a call to
/// that tool has been dispatched.
pub struct Collaborative {
    exit_on_tool: Option<String>,
}

impl Collaborative {
    /// A policy that ends only when the model ends its turn or an `Interrupt` arrives.
    pub fn new() -> Self {
        Self { exit_on_tool: None }
    }

    /// Also end once a call to the tool `name` has been dispatched.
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
            // A signal a tool is waiting on via `cx.wait_for_signal()` stays queued until this
            // drain picks it up.
            while let Some(signal) = session.try_signal() {
                match signal {
                    Signal::Deliver(d) => {
                        session
                            .push(Message { role: Role::User, content: d.into_content() })
                            .await?;
                    }
                    Signal::Interrupt => return Ok(last_assistant(&session)),
                }
            }

            let outcome = session.step(session.build_request().force_tool_call()).await?;
            let action = next_action(&outcome)?;
            let exit = self
                .exit_on_tool
                .as_deref()
                .is_some_and(|name| outcome.tool_uses().iter().any(|tu| tu.name == name));
            if exit || matches!(action, Action::Finish) {
                break;
            }
        }
        Ok(last_assistant(&session))
    }
}

async fn run_until_end_turn(session: &mut Session) -> Result<Arc<Message>> {
    loop {
        let outcome = session.step(session.build_request()).await?;
        match next_action(&outcome)? {
            Action::Finish => return Ok(outcome.message),
            Action::Continue => {}
        }
    }
}

enum Action {
    Finish,
    Continue,
}

fn next_action(outcome: &Outcome) -> Result<Action> {
    match &outcome.stop {
        stop @ (StopReason::MaxTokens | StopReason::Refusal | StopReason::Other(_)) => {
            Err(Error::UnexpectedStop(stop.clone()))
        }
        _ if !outcome.tool_uses().is_empty() => Ok(Action::Continue),
        StopReason::ToolUse | StopReason::Pause => Ok(Action::Continue),
        StopReason::EndTurn | StopReason::StopSequence => Ok(Action::Finish),
    }
}

fn last_assistant(session: &Session) -> Arc<Message> {
    session.last_assistant().unwrap_or_else(|| Arc::new(Message::assistant("")))
}
