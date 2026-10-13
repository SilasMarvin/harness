//! Mailbox-aware work and terminal-tool completion for collaborating agents.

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
use harness_core::ToolChoice;

use crate::Action;
use crate::Start;
use crate::next_action;
use crate::start;

/// Mailbox-driven policy for multi-agent conversations. Each iteration drains pending signals
/// without blocking (deliveries become user messages), calls the model with a forced tool call,
/// and dispatches the resulting tool calls. With no input, an empty history or only instructions
/// ([`Start::Nothing`]), it first waits for a delivery. A history that already ends with a finished
/// answer is returned without calling the model, and one ending in a reply that stopped short
/// fails as that turn did.
///
/// Every request forces a tool call, so a model that follows it never ends its turn on its own.
/// The policy ends when an `Interrupt` is drained, when its inbox closes while it waits for a
/// delivery, or, if [`exit_on_tool`](Self::exit_on_tool) is set, once a call to that tool has
/// succeeded. A reply that ends the turn without a tool use, from a model that ignores the forced
/// call, ends it too. Its result is the latest assistant message.
#[derive(Debug, Default)]
pub struct Collaborative {
    exit_on_tool: Option<String>,
}

impl Collaborative {
    /// A policy with no exit tool: it ends on an `Interrupt`, or when its inbox closes while it
    /// waits for a delivery.
    pub fn new() -> Self {
        Self::default()
    }

    /// Also end once a call to the tool `name` has returned a result that is not an error. A
    /// failed call is shown to the model like any other, so it can try again.
    pub fn exit_on_tool(mut self, name: impl Into<String>) -> Self {
        self.exit_on_tool = Some(name.into());
        self
    }
}

#[async_trait]
impl Policy for Collaborative {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let mut waiting = match start(&session) {
            Start::Nothing => true,
            Start::Answered(answer) => return Ok(answer),
            Start::StoppedShort(stop) => return Err(Error::UnexpectedStop(stop)),
            Start::Unanswered { .. } => false,
        };
        loop {
            if waiting {
                match session.cx().wait_for_signal().await {
                    Ok(()) => {}
                    Err(Error::Closed) => break,
                    Err(e) => return Err(e),
                }
            }
            // A signal a tool is waiting on via `cx.wait_for_signal()` stays queued until this
            // drain picks it up.
            while let Some(signal) = session.try_signal() {
                match signal {
                    Signal::Deliver(d) => {
                        session.push(Message::new(Role::User, d.into_content())).await?;
                        waiting = false;
                    }
                    Signal::Interrupt => return Ok(last_assistant(&session)),
                }
            }
            if waiting {
                continue;
            }

            let mut request = session.build_request().await?;
            request.params.tool_choice = Some(ToolChoice::Required);
            let outcome = session.step(request).await?;
            let exit = self
                .exit_on_tool
                .as_deref()
                .is_some_and(|name| succeeded(&session, &outcome, name));
            if exit || next_action(&outcome)? == Action::Finish {
                break;
            }
        }
        Ok(last_assistant(&session))
    }
}

/// Whether the current turn called tool `name` and a result answers one of those calls without
/// an error.
fn succeeded(session: &Session, outcome: &Outcome, name: &str) -> bool {
    let ids: Vec<&str> = outcome
        .tool_uses()
        .into_iter()
        .filter(|tu| tu.name == name)
        .map(|tu| tu.id.as_str())
        .collect();
    session.tool_results(outcome).into_iter().any(|r| !r.is_error && ids.contains(&r.id.as_str()))
}

/// The history's latest assistant message, whether a reply or seeded, or an empty one.
fn last_assistant(session: &Session) -> Arc<Message> {
    let latest = session.history().iter().rev().find(|m| m.role == Role::Assistant);
    latest.cloned().unwrap_or_else(|| Arc::new(Message::assistant("")))
}
