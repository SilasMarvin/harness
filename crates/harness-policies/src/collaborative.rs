//! Inbox-driven work and terminal-tool completion for collaborating agents.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Block;
use harness_core::Delivery;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;

use crate::Action;
use crate::DeliveryMessage;
use crate::Start;
use crate::TurnLoop;
use crate::Turns;
use crate::serve::latest_call_has_ended;
use crate::serve::record_end;
use crate::start;

/// Inbox-driven policy for multi-agent conversations. Each iteration drains the inbox without
/// waiting (each delivery becomes a user message, [`delivery_message`](Self::delivery_message)),
/// calls the model with the request as built, and dispatches the resulting tool calls. With no
/// input ([`Start::NoInput`]), or resumed after an interrupt ([`Start::Interrupted`]), it first
/// waits for a delivery. It goes on from where its history was left, as [`TurnLoop::resume`] does,
/// after a drain: unless that brought input, a history that already ends with a finished answer, or
/// a successful call to the finish tool, is returned without calling the model, and one ending in a
/// reply that stopped short does what its [`Turns`] say of that reply. So give input to an agent
/// that may have finished as the [`prompt`](harness_core::ResumeBuilder::prompt) or
/// [`seed`](harness_core::ResumeBuilder::seed) of its resume. A delivery sent once it is resumed
/// may come after that drain, and is then dropped as at any finish.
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
/// Each time it stops to wait or to finish, it records a [`Served`](crate::Served) naming the
/// deliveries it took in this run since the one before, and how that work ended.
///
/// A delivery whose message the history cannot hold ([`Session::push`]), such as one with a tool
/// use, fails by itself: a [`Served`](crate::Served) naming only it says why, and a request is
/// answered with that error. The policy goes on without it.
///
/// It answers no other requests: a delivery sent with [`Cx::request`](harness_core::Cx::request) is
/// folded in as any other, and its requester waits until its timeout or until the agent finishes.
#[derive(Debug)]
pub struct Collaborative {
    finish_on_tool: Option<String>,
    delivery_message: DeliveryMessage,
    turns: Turns,
}

impl Collaborative {
    /// A policy with no finish tool that steps the model under `turns`; [`Turns::max_turns`] caps
    /// its whole run.
    pub fn new(turns: Turns) -> Self {
        Self { finish_on_tool: None, delivery_message: DeliveryMessage::default(), turns }
    }

    /// Also end once a call to the tool `name` has returned a result that is not an error. A
    /// failed call is shown to the model like any other, so it can try again.
    ///
    /// The other calls of that reply run too, but the model sees none of their results, a failure
    /// included.
    ///
    /// The agent's result is then the assistant message that made the call, which often has no
    /// text. The tool's result follows it in the agent's history, as
    /// [`AgentHandle::snapshot`](harness_core::AgentHandle::snapshot) shows. A tool that returns a
    /// sub-agent's final text, such as `harness_tools::TaskTool`, fails for a sub-agent that ends
    /// without any.
    pub fn finish_on_tool(mut self, name: impl Into<String>) -> Self {
        self.finish_on_tool = Some(name.into());
        self
    }

    /// Append `f(delivery)`, a user message, for each delivery drained, as to show the model who
    /// sent it ([`Delivery::from`]), or to give the message an [`id`](Message::id) that its
    /// sender put in the content, in a [`Custom`](harness_core::Custom) block. By default the
    /// message holds the delivery's content.
    pub fn delivery_message(
        mut self,
        f: impl Fn(&Delivery) -> Message + Send + Sync + 'static,
    ) -> Self {
        self.delivery_message = DeliveryMessage::new(f);
        self
    }
}

#[async_trait]
impl Policy for Collaborative {
    fn name(&self) -> Cow<'static, str> {
        "Collaborative".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut work = Work::default();
        let result = self.work(session, &mut work).await;
        if work.under_way {
            record_end(session, work.deliveries, &result).await?;
        }
        result
    }
}

/// What the policy does between two waits.
#[derive(Default)]
struct Work {
    under_way: bool,
    /// The deliveries taken for it.
    deliveries: Vec<DeliveryId>,
}

/// What a drain of the inbox found.
struct Drained {
    /// It appended a delivery.
    input: bool,
    closed: bool,
}

impl Collaborative {
    async fn work(&self, session: &mut Session, work: &mut Work) -> Result<Arc<Message>> {
        let mut turns = TurnLoop::new(&self.turns);
        // Whether the history holds input the model has not had a turn on.
        let mut unseen = !matches!(start(session), Start::NoInput | Start::Interrupted);
        if unseen {
            let ended = session.restored_len() > 0 && latest_call_has_ended(session).await?;
            // Unless a pass goes on from it, a history that ends in a reply brings no work.
            let replied = matches!(start(session), Start::Answered(_) | Start::Failed(_));
            work.under_way = !(ended && (replied || self.has_finished(session)));
            match self.go_on(session, work).await {
                Ok((_, Some((answer, Action::Finish)))) => return Ok(answer),
                Ok(_) if self.has_finished(session) => return Ok(last_assistant(session)),
                Ok((resumed, _)) => {
                    turns = resumed;
                    work.under_way = true;
                }
                Err(Error::Interrupted) => {
                    self.interrupted(session, work).await?;
                    if session.is_inbox_closed() {
                        return Ok(last_assistant(session));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        loop {
            if !work.under_way {
                match session.cx().wait_for_delivery().await {
                    Ok(()) => {}
                    Err(Error::Closed | Error::Interrupted) => break,
                    Err(e) => return Err(e),
                }
            }
            let drained = self.drain(session, work).await?;
            unseen |= drained.input;
            if drained.closed && !unseen {
                break;
            }
            if !work.under_way {
                continue;
            }

            let stepped = match session.build_request().await {
                Ok(request) => session.step(request, self.turns.max_tool_concurrency).await,
                Err(e) => Err(e),
            };
            let outcome = match self.turns.on_refused.recover(session, stepped).await {
                Err(Error::Interrupted) => {
                    self.interrupted(session, work).await?;
                    if session.is_inbox_closed() {
                        break;
                    }
                    continue;
                }
                outcome => match outcome? {
                    Some(outcome) => outcome,
                    None => continue,
                },
            };
            unseen = false;
            if self.has_finished(session)
                || turns.next_action(session, &outcome).await? == Action::Finish
            {
                break;
            }
        }
        Ok(last_assistant(session))
    }

    /// Go on from the history as it was left. What is queued is read before the last reply is
    /// judged, since a reply that input follows neither finishes the work nor fails it.
    async fn go_on<'a>(
        &'a self,
        session: &mut Session,
        work: &mut Work,
    ) -> Result<(TurnLoop<'a>, Option<(Arc<Message>, Action)>)> {
        session.dispatch(self.turns.max_tool_concurrency).await?;
        self.drain(session, work).await?;
        TurnLoop::resume(&self.turns, session).await
    }

    /// Append the deliveries queued, without waiting for one.
    async fn drain(&self, session: &mut Session, work: &mut Work) -> Result<Drained> {
        let mut input = false;
        loop {
            match session.try_recv() {
                Ok(Some(d)) => {
                    if self.delivery_message.append(session, &d).await? {
                        work.under_way = true;
                        work.deliveries.push(d.id());
                        input = true;
                    }
                }
                Ok(None) => return Ok(Drained { input, closed: false }),
                Err(Error::Closed) => return Ok(Drained { input, closed: true }),
                Err(e) => return Err(e),
            }
        }
    }

    /// End `work`, which an interrupt stopped.
    async fn interrupted(&self, session: &Session, work: &mut Work) -> Result<()> {
        let Work { deliveries, .. } = std::mem::take(work);
        record_end(session, deliveries, &Err(Error::Interrupted)).await
    }

    /// Whether the history ends with the results of the latest assistant message's tool uses, one
    /// of them a success of the finish tool.
    fn has_finished(&self, session: &Session) -> bool {
        let Some(name) = &self.finish_on_tool else { return false };
        let history = session.history();
        let Some(at) = history.iter().rposition(|m| m.role == Role::Assistant) else {
            return false;
        };
        let (calls, results) = (history[at].tool_uses(), &history[at + 1..]);
        results.iter().all(|m| m.role == Role::Tool)
            && results.iter().flat_map(|m| &m.content).filter_map(Block::as_tool_result).any(|r| {
                !r.is_error && calls.iter().any(|call| call.name == *name && call.id == r.id)
            })
    }
}

/// The history's latest assistant message, whether a reply or seeded, or an empty one.
fn last_assistant(session: &Session) -> Arc<Message> {
    let latest = session.history().iter().rev().find(|m| m.role == Role::Assistant);
    latest.cloned().unwrap_or_else(|| Arc::new(Message::assistant("")))
}
