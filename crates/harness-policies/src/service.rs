//! Sequential delivery handling for long-lived service agents.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Limit;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::Signal;
use harness_core::clone_content;

use crate::Action;
use crate::Seed;
use crate::next_action;
use crate::seed;

/// Serves deliveries one at a time: each becomes a user message, followed by a full turn.
///
/// Every delivery gets its own turn, a plain send as much as a request, in the order they arrive.
/// The history keeps every delivery and answer, so later turns see the earlier ones.
///
/// When the sender asked for a reply ([`Cx::request`](harness_core::Cx::request)), the turn's
/// final message is the reply, and a failed turn is answered with
/// [`reply_error`](harness_core::Cx::reply_error), so the request fails with
/// [`Error::ErrorReply`]. A request whose sender stopped waiting before its turn
/// ([`Delivery::is_withdrawn`](harness_core::Delivery::is_withdrawn)) is skipped with
/// [`Session::discard`], which reports it. One whose sender stops waiting during its turn is still
/// served, and the refused reply is ignored: the answer stays in the history although nobody
/// received it.
///
/// The service reads its inbox only between turns: deliveries that arrive during a turn wait for
/// it to end. So while one of its own tools waits on a request, it serves nothing, and two
/// services whose tools request each other both wait until a request times out.
///
/// Input the service is spawned with that the model has yet to answer ([`Seed::Unanswered`]) is
/// served first, before any delivery; if that turn fails, the agent fails, since nobody else would
/// learn of it. Unanswered input a resume restored from the journal, with no new input, is served
/// first too, but a failure is served past as a delivery's is: its sender is gone, and failing
/// would fail every later resume the same way. It stays unanswered, so each resume tries it again
/// until a later turn succeeds. A history holding only instructions has nothing to serve, and one
/// ending in an answer or in a reply that stopped short is not served again: that turn already
/// ran.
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
    /// without ending. The service then serves the next delivery.
    ///
    /// Prefer this to a lifetime cap such as `harness_middleware::TurnLimit` for a long-lived
    /// service: once a lifetime cap is spent, the service keeps running but fails every delivery
    /// after it.
    pub fn max_turns_per_delivery(mut self, max: u32) -> Self {
        self.max_turns_per_delivery = Some(max);
        self
    }
}

#[async_trait]
impl Policy for Service {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let mut last_answer = match seed(&session) {
            Seed::Nothing => None,
            Seed::Answered(answer) => Some(answer),
            // A reply that stopped short was reported when its turn failed. It is not an answer,
            // and asking again would repeat the turn.
            Seed::StoppedShort(_) => None,
            Seed::Unanswered { restored: false } => Some(self.serve(&mut session).await?),
            Seed::Unanswered { restored: true } => match self.serve(&mut session).await {
                Ok(answer) => Some(answer),
                Err(e) if can_serve_past(&e) => None,
                Err(e) => return Err(e),
            },
        };
        loop {
            let delivery = match session.next_signal().await {
                Ok(Signal::Deliver(d)) => d,
                Ok(Signal::Interrupt) | Err(Error::Closed) => break,
                Err(e) => return Err(e),
            };
            if delivery.is_withdrawn() {
                session.discard(delivery);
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
            let request = session.build_request().await?;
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
            | Error::UnansweredToolUses(_)
    )
}
