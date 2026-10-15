//! Inbox-driven work and terminal-tool completion for collaborating agents.

use std::borrow::Cow;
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

use crate::Action;
use crate::DeliveryContent;
use crate::Start;
use crate::TurnLoop;
use crate::Turns;
use crate::start;

/// Inbox-driven policy for multi-agent conversations. Each iteration drains the inbox without
/// waiting (each delivery becomes a user message, [`delivery_content`](Self::delivery_content)),
/// calls the model with the request as built, and dispatches the resulting tool calls. With no
/// input ([`Start::NoInput`]), or resumed after an interrupt ([`Start::Interrupted`]), it first
/// waits for a delivery. A history that already ends with a finished answer is returned without
/// calling the model, and one ending in a failed reply fails as that reply did.
///
/// The policy ends when the model answers without a tool use, or, if
/// [`finish_on_tool`](Self::finish_on_tool) is set, once a call to that tool has succeeded. It
/// leaves the request's tool choice as the agent's [`ModelParams`](harness_core::ModelParams) set
/// it; with [`ToolChoice::Required`](harness_core::ToolChoice::Required) there, only the finish
/// tool or a close ends it. Closing its inbox ends it at the first drain after the model has had a
/// turn on all its input, including deliveries queued before the close; the tool calls of that last
/// turn run, but the model does not see their results. Cancel the agent to stop it at once. An
/// interrupt ([`AgentHandle::interrupt`](harness_core::AgentHandle::interrupt)) does not end it:
/// it waits for the next delivery, then goes on with everything the model has not had a turn on.
/// An interrupt that lands while its inbox is closed ends it, without the deliveries still
/// queued: close the inbox, then interrupt, to finish it now. Its result is the latest assistant
/// message.
///
/// It answers no requests: a delivery sent with [`Cx::request`](harness_core::Cx::request) is
/// folded in as any other, and its requester waits until its timeout or until the agent finishes.
#[derive(Debug)]
pub struct Collaborative {
    finish_on_tool: Option<String>,
    delivery_content: DeliveryContent,
    turns: Turns,
}

impl Collaborative {
    /// A policy with no finish tool that steps the model under `turns`; [`Turns::max_turns`] caps
    /// its whole run.
    pub fn new(turns: Turns) -> Self {
        Self { finish_on_tool: None, delivery_content: DeliveryContent::default(), turns }
    }

    /// Also end once a call to the tool `name` has returned a result that is not an error. A
    /// failed call is shown to the model like any other, so it can try again.
    ///
    /// The agent's result is then the assistant message that made the call, which often has no
    /// text. The tool's result follows it in the agent's history, as
    /// [`AgentHandle::snapshot`](harness_core::AgentHandle::snapshot) shows.
    pub fn finish_on_tool(mut self, name: impl Into<String>) -> Self {
        self.finish_on_tool = Some(name.into());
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
}

#[async_trait]
impl Policy for Collaborative {
    fn name(&self) -> Cow<'static, str> {
        "Collaborative".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut waiting = match start(session) {
            Start::NoInput | Start::Interrupted => true,
            Start::Answered(answer) => return Ok(answer),
            Start::Failed(stop) => return Err(Error::UnexpectedStop(stop)),
            Start::Pending { .. } => false,
        };
        // Whether the history holds input the model has not had a turn on.
        let mut unseen = !waiting;
        let mut turns = TurnLoop::new(&self.turns);
        loop {
            if waiting {
                match session.cx().wait_for_delivery().await {
                    Ok(()) => {}
                    Err(Error::Closed | Error::Interrupted) => break,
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

            let stepped = match session.build_request().await {
                Ok(request) => session.step(request, self.turns.max_tool_concurrency).await,
                Err(e) => Err(e),
            };
            let outcome = match stepped {
                Err(Error::Interrupted) if session.is_inbox_closed() => break,
                Err(Error::Interrupted) => {
                    waiting = true;
                    continue;
                }
                outcome => outcome?,
            };
            unseen = false;
            let finish = self
                .finish_on_tool
                .as_deref()
                .is_some_and(|name| succeeded(session, &outcome, name));
            if finish || turns.next_action(session, &outcome).await? == Action::Finish {
                break;
            }
        }
        Ok(last_assistant(session))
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
