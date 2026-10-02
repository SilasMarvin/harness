//! Reference policies for harness-core.
//!
//! - [`Chat`]: request/response. Calls the model, dispatches tool calls, and repeats until the
//!   model ends its turn.
//! - [`Service`]: mailbox-driven. Idles until a peer delivers a message, runs a full turn on it,
//!   answers it if the sender asked for a reply, then waits again.
//! - [`Collaborative`]: mailbox-aware worker for multi-agent conversations. Works continuously,
//!   folding delivered messages into history as they arrive.
//! - [`StructuredOutput`]: like `Chat`, but the final reply must be a JSON value of a given type; a
//!   reply that is not is sent back to the model with the reason.
//!
//! Each handles a model reply with [`next_action`]: [`Session::step`] has already answered any
//! tool uses in it, whatever the stop reason. Then `MaxTokens`, `Refusal`, and `Other` fail with
//! [`Error::UnexpectedStop`]; a reply with tool uses continues so the model sees their results;
//! `Pause` calls the model again to resume; `EndTurn` and `StopSequence` end the turn; and a
//! `ToolUse` stop with no tool uses fails. Each reads a history it is spawned or resumed with
//! through [`answered`] first, so a finished answer is not asked again and a failed one fails
//! again. Custom policies can reuse [`run_until_end_turn`], [`next_action`], and [`answered`].

mod structured;

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Limit;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Request;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::Signal;
use harness_core::StopReason;
use harness_core::ToolResult;
use harness_core::clone_content;
pub use structured::StructuredOutput;

/// Calls the model and dispatches tool calls until the model ends its turn.
///
/// A history that already ends with a finished answer, as when a finished agent is resumed with
/// no new input, is returned without calling the model; see [`answered`]. An empty history fails
/// with [`Error::Policy`].
pub struct Chat;

#[async_trait]
impl Policy for Chat {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        require_history(&session, "Chat")?;
        if let Some(answer) = answered(&session)? {
            return Ok(answer);
        }
        run_until_end_turn(&mut session, Session::build_request).await
    }
}

/// Serves deliveries one at a time: each becomes a user message, followed by a full turn.
///
/// When the sender asked for a reply ([`Cx::request`](harness_core::Cx::request)), the turn's
/// final message is the reply, and a failed turn is answered with
/// [`reply_error`](harness_core::Cx::reply_error), so the request fails with
/// [`Error::ErrorReply`]. A request whose sender stopped waiting before its turn
/// ([`Delivery::is_withdrawn`](harness_core::Delivery::is_withdrawn)) is skipped.
///
/// A history the service is spawned or resumed with that the model has yet to answer (see
/// [`answered`]) is served first, before any delivery; if that turn fails, the agent fails, since
/// nobody else would learn of it.
///
/// A failed delivery's turn does not end the service; it waits for the next delivery. It ends on
/// [`Signal::Interrupt`], once its inbox closes, or on an error that leaves it unable to continue:
/// cancellation, shutdown, or a journal failure. Its result is the last turn that succeeded.
/// Cancelled while idle, it fails with [`Error::Cancelled`].
#[derive(Debug, Default)]
pub struct Service {
    max_turns_per_delivery: Option<u32>,
}

impl Service {
    /// A service with no limit on the model calls one delivery may take.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fail a delivery's turn with [`Error::BudgetExceeded`] once it has made `max` model calls
    /// without ending. The service then serves the next delivery. For a cap over the agent's whole
    /// life, layer `harness_middleware::TurnLimit` instead.
    pub fn max_turns_per_delivery(mut self, max: u32) -> Self {
        self.max_turns_per_delivery = Some(max);
        self
    }
}

#[async_trait]
impl Policy for Service {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let mut last_answer = session.last_assistant();
        let pending =
            !session.history().is_empty() && answered(&session).is_ok_and(|a| a.is_none());
        if pending {
            last_answer = Some(self.serve(&mut session).await?);
        }
        loop {
            let delivery = match session.next_signal().await {
                Ok(Signal::Deliver(d)) => d,
                Ok(Signal::Interrupt) | Err(Error::Closed) => break,
                Err(e) => return Err(e),
            };
            if delivery.is_withdrawn() {
                continue;
            }
            session.push(Message::new(Role::User, clone_content(delivery.content()))).await?;
            let result = self.serve(&mut session).await;
            match &result {
                Ok(answer) => last_answer = Some(answer.clone()),
                Err(e) if !can_serve_past(e) => return result,
                Err(_) => {}
            }
            if delivery.reply_to().is_some() {
                let cx = session.cx();
                // The requester may have stopped waiting; nobody else needs the reply.
                let _ = match &result {
                    Ok(message) => cx.reply(&delivery, clone_content(&message.content)).await,
                    Err(e) => cx.reply_error(&delivery, e.to_string()).await,
                };
            }
        }
        Ok(last_answer.unwrap_or_else(|| Arc::new(Message::assistant(""))))
    }
}

impl Service {
    async fn serve(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut turns = 0;
        loop {
            if let Some(max) = self.max_turns_per_delivery
                && turns >= max
            {
                let (max, spent) = (u64::from(max), u64::from(turns));
                return Err(Error::BudgetExceeded { limit: Limit::Turns, max, spent });
            }
            turns += 1;
            let request = session.prepare_request().await?;
            let outcome = session.step(request).await?;
            if let Action::Finish = next_action(&outcome)? {
                return Ok(outcome.message);
            }
        }
    }
}

/// Errors that end one turn but leave the history valid and the service able to take the next
/// delivery. Anything else ends the service.
fn can_serve_past(e: &Error) -> bool {
    matches!(
        e,
        Error::Provider(_)
            | Error::UnexpectedStop(_)
            | Error::BudgetExceeded { .. }
            | Error::Policy(_)
            | Error::Tool(_)
            | Error::UnansweredToolUses(_)
    )
}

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

            let request = session.prepare_request().await?.force_tool_call();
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

/// Whether `outcome` called tool `name` and the last message, the dispatched results, answers
/// one of those calls without an error.
fn succeeded(session: &Session, outcome: &Outcome, name: &str) -> bool {
    let ids: Vec<&str> = outcome
        .tool_uses()
        .into_iter()
        .filter(|tu| tu.name == name)
        .map(|tu| tu.id.as_str())
        .collect();
    let Some(results) = session.history().last().filter(|m| m.role == Role::Tool) else {
        return false;
    };
    results
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        .any(|r| !r.is_error && ids.contains(&r.id.as_str()))
}

/// Step the session with `request(session)` until [`next_action`] says the turn is over, and
/// return the final reply. Context middleware settles before `request` reads the session.
pub async fn run_until_end_turn(
    session: &mut Session,
    request: impl Fn(&Session) -> Request + Send,
) -> Result<Arc<Message>> {
    loop {
        session.prepare_request().await?;
        let outcome = session.step(request(session)).await?;
        if let Action::Finish = next_action(&outcome)? {
            return Ok(outcome.message);
        }
    }
}

/// What a policy should do after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The model ended its turn.
    Finish,
    /// Call the model again: it used tools, or paused.
    Continue,
}

/// How the reference policies read a step's outcome; see the [crate docs](crate). Fails with
/// [`Error::UnexpectedStop`] for `MaxTokens`, `Refusal`, `Other`, and a `ToolUse` stop with no tool
/// uses.
pub fn next_action(outcome: &Outcome) -> Result<Action> {
    action(&outcome.stop, !outcome.tool_uses().is_empty())
}

fn action(stop: &StopReason, used_tools: bool) -> Result<Action> {
    match stop {
        StopReason::MaxTokens | StopReason::Refusal | StopReason::Other(_) => {
            Err(Error::UnexpectedStop(stop.clone()))
        }
        _ if used_tools => Ok(Action::Continue),
        StopReason::Pause => Ok(Action::Continue),
        StopReason::ToolUse => Err(Error::UnexpectedStop(stop.clone())),
        StopReason::EndTurn | StopReason::StopSequence => Ok(Action::Finish),
    }
}

/// The finished answer a history already ends with, as when a finished agent is resumed with no
/// new input: its last message is a model reply ([`Session::last_stop`]) that [`next_action`]
/// reads as finished. `None` when the model has more to do: the last message is anything else
/// (including an assistant message a policy pushed itself, which the next call continues), or a
/// reply that paused or used tools. Fails as `next_action` does for a reply that stopped short.
pub fn answered(session: &Session) -> Result<Option<Arc<Message>>> {
    let (Some(last), Some(stop)) = (session.history().last(), session.last_stop()) else {
        return Ok(None);
    };
    match action(stop, !last.tool_uses().is_empty())? {
        Action::Finish => Ok(Some(last.clone())),
        Action::Continue => Ok(None),
    }
}

/// Fails with [`Error::Policy`] for an empty history, which gives the model nothing to answer.
pub(crate) fn require_history(session: &Session, policy: &str) -> Result<()> {
    if session.history().is_empty() {
        return Err(Error::Policy(format!("{policy} needs a prompt; the history is empty")));
    }
    Ok(())
}

fn last_assistant(session: &Session) -> Arc<Message> {
    session.last_assistant().unwrap_or_else(|| Arc::new(Message::assistant("")))
}
