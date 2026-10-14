//! Inbox-driven work and terminal-tool completion for collaborating agents.

use std::borrow::Cow;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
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
/// calls the model, by default with a forced tool call
/// ([`force_tool_use`](Self::force_tool_use)), and dispatches the resulting tool calls. With no
/// input
/// ([`Start::NoInput`]), it first waits for a delivery. A history that already ends with a finished
/// answer is returned without calling the model, and one ending in a failed reply fails as that
/// turn did.
///
/// The policy ends when a reply ends the turn without a tool use, or, if
/// [`exit_on_tool`](Self::exit_on_tool) is set, once a call to that tool has succeeded, unless
/// [`hold_until`](Self::hold_until) holds that answer. Closing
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
    force_tool_use: bool,
    hold: Option<Hold>,
    max_tool_concurrency: NonZeroUsize,
}

impl Collaborative {
    /// A policy with no exit tool that runs at most `max_tool_concurrency` tool calls at a time
    /// and continues up to 3 cut-off replies in a row.
    pub fn new(max_tool_concurrency: NonZeroUsize) -> Self {
        Self {
            exit_on_tool: None,
            delivery_content: DeliveryContent::default(),
            max_continuations: DEFAULT_MAX_CONTINUATIONS,
            force_tool_use: true,
            hold: None,
            max_tool_concurrency,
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

    /// Whether every model call must call a tool ([`ToolChoice::Required`]), as by default. With
    /// `false`, each request keeps the tool choice it was built with.
    pub fn force_tool_use(mut self, force: bool) -> Self {
        self.force_tool_use = force;
        self
    }

    /// Hold an answer that would end the policy until the future `until(cx)` completes, `cx`
    /// being the agent's. While the answer is held, deliveries are folded in as usual and the
    /// model gets a turn on them, which may answer again; `until` is called afresh for each
    /// answer, so its future should complete at once if its condition already holds. Once it
    /// completes, the policy ends with the answer, after a turn on any deliveries queued by then.
    /// Closing the inbox ends a held policy without waiting for `until`.
    pub fn hold_until<F>(mut self, until: impl Fn(&Cx) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.hold = Some(Hold(Box::new(move |cx| Box::pin(until(cx)))));
        self
    }

    /// Continue at most `max` replies in a row cut off at the output token limit; see
    /// [`Continuations`](crate::Continuations). 0 fails at the first.
    pub fn max_continuations(mut self, max: u32) -> Self {
        self.max_continuations = max;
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
            Start::NoInput => true,
            Start::Answered(answer) => return Ok(answer),
            Start::Failed(stop) => return Err(Error::UnexpectedStop(stop)),
            Start::Pending { .. } => false,
        };
        // Whether the history holds input the model has not had a turn on.
        let mut unseen = !waiting;
        let mut continuations = Continuations::new(self.max_continuations);
        // Whether the model has answered and `hold` keeps the policy from ending.
        let mut held = false;
        loop {
            let mut released = false;
            if waiting {
                let woke = match (&self.hold, held) {
                    (Some(hold), true) => hold.wait(session.cx()).await,
                    _ => session.cx().wait_for_delivery().await.map(|()| false),
                };
                match woke {
                    Ok(met) => released = met,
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
            if (closed || released) && !unseen {
                break;
            }
            if waiting {
                continue;
            }
            held = false;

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
                if self.hold.is_none() {
                    break;
                }
                held = true;
                waiting = true;
            }
        }
        Ok(last_assistant(session))
    }
}

impl Collaborative {
    /// One model call, with a forced tool call if so set, and its tool calls.
    async fn turn(&self, session: &mut Session) -> Result<Outcome> {
        let mut request = session.build_request().await?;
        if self.force_tool_use {
            request.params.tool_choice = ToolChoice::Required;
        }
        session.step(request, self.max_tool_concurrency).await
    }
}

type HoldFn = dyn Fn(&Cx) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync;

/// The condition [`Collaborative::hold_until`] holds an answer until.
struct Hold(Box<HoldFn>);

impl Hold {
    /// Wait until the condition holds, `true`, or a delivery arrives, `false`.
    async fn wait(&self, cx: &Cx) -> Result<bool> {
        let mut until = (self.0)(cx);
        let mut delivery = std::pin::pin!(cx.wait_for_delivery());
        std::future::poll_fn(|task| {
            if until.as_mut().poll(task).is_ready() {
                return Poll::Ready(Ok(true));
            }
            delivery.as_mut().poll(task).map(|ready| ready.map(|()| false))
        })
        .await
    }
}

impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hold")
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
