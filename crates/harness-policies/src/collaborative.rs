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
use harness_core::ToolResult;

use crate::Action;
use crate::answered;
use crate::next_action;

/// Mailbox-driven policy for multi-agent conversations. Each iteration drains pending signals
/// without blocking (deliveries become user messages), calls the model with a forced tool call,
/// and dispatches the resulting tool calls. With an empty history it first waits for a delivery.
///
/// The policy ends when the model ends its turn, when an `Interrupt` is drained, or, if
/// [`exit_on_tool`](Self::exit_on_tool) is set, once a call to that tool has succeeded.
#[derive(Debug, Default)]
pub struct Collaborative {
    exit_on_tool: Option<String>,
}

impl Collaborative {
    /// A policy that ends only when the model ends its turn or an `Interrupt` arrives.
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
        if let Some(answer) = answered(&session)? {
            return Ok(answer);
        }
        loop {
            if session.history().is_empty() {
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
                    }
                    Signal::Interrupt => return Ok(last_assistant(&session)),
                }
            }
            if session.history().is_empty() {
                continue;
            }

            let request = session.build_request().await?.force_tool_call();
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

/// Whether the current turn called tool `name` and its dispatched results answer one of
/// those calls without an error.
fn succeeded(session: &Session, outcome: &Outcome, name: &str) -> bool {
    let ids: Vec<&str> = outcome
        .tool_uses()
        .into_iter()
        .filter(|tu| tu.name == name)
        .map(|tu| tu.id.as_str())
        .collect();
    session
        .history()
        .iter()
        .rev()
        .take_while(|message| message.role == Role::Tool)
        .flat_map(|message| &message.content)
        .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        .any(|r| !r.is_error && ids.contains(&r.id.as_str()))
}

fn last_assistant(session: &Session) -> Arc<Message> {
    session.last_assistant().unwrap_or_else(|| Arc::new(Message::assistant("")))
}
