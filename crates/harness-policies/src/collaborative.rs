//! Inbox-driven work and terminal-tool completion for collaborating agents.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Delivery;
use harness_core::Error;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::ToolChoice;

use crate::Action;
use crate::Continuations;
use crate::DEFAULT_MAX_CONTINUATIONS;
use crate::DeliveryContent;
use crate::Start;
use crate::start;

/// Inbox-driven policy for multi-agent conversations. Each iteration drains the inbox without
/// waiting (each delivery becomes a user message, [`delivery_content`](Self::delivery_content)),
/// calls the model with a forced tool call, and dispatches the resulting tool calls. With no input
/// ([`Start::NoInput`]), it first waits for a delivery. A history that already ends with a finished
/// answer is returned without calling the model, and one ending in a failed reply fails as that
/// turn did.
///
/// The policy ends when a reply ends the turn without a tool use, or, if
/// [`exit_on_tool`](Self::exit_on_tool) is set, once a call to that tool has succeeded. Closing
/// its inbox ends it at the first drain after the model has had a turn on all its input,
/// including deliveries queued before the close; the tool calls of that last turn run, but the
/// model does not see their results. Cancel the agent to stop it at once. An interrupt
/// ([`AgentHandle::interrupt`](harness_core::AgentHandle::interrupt)) does not end it: it waits
/// for the next delivery, then goes on with everything the model has not had a turn on. Its result
/// is the latest assistant message.
#[derive(Debug)]
pub struct Collaborative {
    exit_on_tool: Option<String>,
    delivery_content: DeliveryContent,
    max_continuations: u32,
}

impl Collaborative {
    /// A policy with no exit tool, that continues up to 3 cut-off replies in a row.
    pub fn new() -> Self {
        Self {
            exit_on_tool: None,
            delivery_content: DeliveryContent::default(),
            max_continuations: DEFAULT_MAX_CONTINUATIONS,
        }
    }

    /// Also end once a call to the tool `name` has returned a result that is not an error. A
    /// failed call is shown to the model like any other, so it can try again.
    ///
    /// The agent's result is then the assistant message that made the call, which often has no
    /// text. The tool's result follows it in the agent's history, as
    /// [`AgentHandle::snapshot`](harness_core::AgentHandle::snapshot) shows.
    pub fn exit_on_tool(mut self, name: impl Into<String>) -> Self {
        self.exit_on_tool = Some(name.into());
        self
    }

    /// Append a user message holding `f(delivery)` for each delivery drained, as to show the
    /// model who sent it ([`Delivery::from`]). By default the message holds the delivery's
    /// content.
    pub fn delivery_content(
        mut self,
        f: impl Fn(&Delivery) -> Content + Send + Sync + 'static,
    ) -> Self {
        self.delivery_content = DeliveryContent::new(f);
        self
    }

    /// Continue at most `max` replies in a row cut off at the output token limit; see
    /// [`Continuations`](crate::Continuations). 0 fails at the first.
    pub fn max_continuations(mut self, max: u32) -> Self {
        self.max_continuations = max;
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
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut waiting = match start(session) {
            Start::NoInput => true,
            Start::Answered(answer) => return Ok(answer),
            Start::Failed(stop) => return Err(Error::UnexpectedStop(stop)),
            Start::Pending { .. } => false,
        };
        // Whether the history holds input the model has not had a turn on.
        let mut unseen = !waiting;
        let mut continuations = Continuations::new(self.max_continuations);
        loop {
            if waiting {
                match session.cx().wait_for_delivery().await {
                    Ok(()) => {}
                    Err(Error::Closed) => break,
                    Err(e) => return Err(e),
                }
            }
            let closed = loop {
                match session.try_recv() {
                    Ok(Some(d)) => {
                        session.push(self.delivery_content.message(&d)).await?;
                        waiting = false;
                        unseen = true;
                    }
                    Ok(None) => break false,
                    Err(Error::Closed) => break true,
                    Err(e) => return Err(e),
                }
            };
            if closed && !unseen {
                break;
            }
            if waiting {
                continue;
            }

            let outcome = match self.turn(session).await {
                Err(Error::Interrupted) => {
                    waiting = true;
                    continue;
                }
                outcome => outcome?,
            };
            unseen = false;
            let exit =
                self.exit_on_tool.as_deref().is_some_and(|name| succeeded(session, &outcome, name));
            if exit || continuations.next_action(session, &outcome).await? == Action::Finish {
                break;
            }
        }
        Ok(last_assistant(session))
    }
}

impl Collaborative {
    /// One model call with a forced tool call, and its tool calls.
    async fn turn(&self, session: &mut Session) -> Result<Outcome> {
        let mut request = session.build_request().await?;
        request.params.tool_choice = ToolChoice::Required;
        session.step(request).await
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
