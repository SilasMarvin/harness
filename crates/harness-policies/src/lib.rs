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
//! `ToolUse` stop with no tool uses fails. [`Collaborative::exit_on_tool`] can finish on a
//! successful terminal tool before interpreting the stop reason. Each reads a history it is
//! spawned or resumed with through [`answered`] first, so a finished answer is not asked again
//! and, except in [`Service`], a failed one fails again. Custom policies can reuse
//! [`run_until_end_turn`], [`next_action`], and [`answered`].

mod collaborative;
mod service;
mod structured;

use std::sync::Arc;

use async_trait::async_trait;
pub use collaborative::Collaborative;
use harness_core::Error;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::StopReason;
pub use service::Service;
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
        run_until_end_turn(&mut session).await
    }
}

/// Step the session until [`next_action`] says the turn is over, and return the final reply.
pub async fn run_until_end_turn(session: &mut Session) -> Result<Arc<Message>> {
    loop {
        let request = session.build_request().await?;
        let outcome = session.step(request).await?;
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
/// new input: its last message is a model reply ([`Session::last_reply`]) that [`next_action`]
/// reads as finished. `None` when the model has more to do: the last message is anything else
/// (including an assistant message a policy pushed itself, which the next call continues), or a
/// reply that paused or used tools. Fails as `next_action` does for a reply that stopped short.
pub fn answered(session: &Session) -> Result<Option<Arc<Message>>> {
    let (Some(last), Some(reply)) = (session.history().last(), session.last_reply()) else {
        return Ok(None);
    };
    if !Arc::ptr_eq(last, &reply.outcome.message) {
        return Ok(None);
    }
    match action(&reply.outcome.stop, !last.tool_uses().is_empty())? {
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
