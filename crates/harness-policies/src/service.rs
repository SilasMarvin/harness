//! Sequential delivery handling for long-lived service agents.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Delivery;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::clone_content;

use crate::DeliveryContent;
use crate::Start;
use crate::Turns;
use crate::run_until_end_turn;
use crate::start;

/// Serves deliveries one at a time, in the order they arrive, or all those queued together with
/// [`batch_deliveries`](Self::batch_deliveries): each becomes a user message
/// ([`delivery_content`](Self::delivery_content)), and [`run_until_end_turn`] calls the model, and
/// dispatches its tool calls, until it answers; [`Turns::max_turns`] caps each delivery. The
/// history keeps every delivery and answer.
///
/// A request ([`Cx::request`](harness_core::Cx::request)) is answered with the model's final
/// message, or with [`reply_error`](harness_core::Cx::reply_error) if serving it fails. A request
/// whose sender stopped waiting before it was served
/// ([`Delivery::is_withdrawn`](harness_core::Delivery::is_withdrawn)) is skipped with
/// [`Session::discard`]. The inbox is read only between deliveries, so while one of the service's
/// own tools waits on a request, it serves nothing.
///
/// Input the model has yet to answer when the service starts ([`Start::Pending`]), such as a
/// prompt, is served before any delivery, as a delivery is. A history with no input, or ending in
/// an answer or a failed reply, is not served.
///
/// Input whose serving fails does not end the service, and neither does an interrupt
/// ([`AgentHandle::interrupt`](harness_core::AgentHandle::interrupt)), whichever input it lands
/// on: a request it was serving is answered with an error reply, and the service waits for the
/// next delivery. It ends once its inbox is closed and drained, or on an error that leaves it
/// unable to continue: cancellation, shutdown, or a journal failure. Its result is the last
/// answer it gave. Cancelled while idle, it fails with [`Error::Cancelled`].
#[derive(Debug)]
pub struct Service {
    turns: Turns,
    delivery_content: DeliveryContent,
    batch_deliveries: bool,
}

impl Service {
    /// A service that serves each delivery under `turns`.
    pub fn new(turns: Turns) -> Self {
        Self { turns, delivery_content: DeliveryContent::default(), batch_deliveries: false }
    }

    /// Append a user message holding `f(delivery)` for each delivery served, as to show the
    /// model who sent it ([`Delivery::from`]). By default the message holds the delivery's
    /// content.
    pub fn delivery_content(
        mut self,
        f: impl Fn(&Delivery) -> Content + Send + Sync + 'static,
    ) -> Self {
        self.delivery_content = DeliveryContent::new(f);
        self
    }

    /// Serve every delivery queued when the service takes one together, in one turn: each is
    /// appended as a user message, in the order they arrived, before the model is called, and
    /// every request among them is answered with that turn's reply or error.
    /// [`Turns::max_turns`] then caps the turn as a whole.
    pub fn batch_deliveries(mut self) -> Self {
        self.batch_deliveries = true;
        self
    }
}

#[async_trait]
impl Policy for Service {
    fn name(&self) -> Cow<'static, str> {
        "Service".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut last_answer = match start(session) {
            Start::NoInput => None,
            Start::Answered(answer) => Some(answer),
            // A reply that stopped short was reported when its turn failed. It is not an answer,
            // and asking again would repeat the turn.
            Start::Failed(_) => None,
            Start::Pending { .. } => match self.serve(session).await {
                Ok(answer) => Some(answer),
                Err(e) if can_serve_past(&e) => None,
                Err(e) => return Err(e),
            },
        };
        loop {
            let mut received = match session.recv().await {
                Ok(delivery) => vec![delivery],
                Err(Error::Closed) => break,
                Err(e) => return Err(e),
            };
            if self.batch_deliveries {
                while let Some(delivery) = queued(session)? {
                    received.push(delivery);
                }
            }
            let mut served = Vec::new();
            for delivery in received {
                if delivery.is_withdrawn() {
                    session.discard(delivery);
                } else {
                    session.push(self.delivery_content.message(&delivery)).await?;
                    served.push(delivery);
                }
            }
            if served.is_empty() {
                continue;
            }
            let result = self.serve(session).await;
            match &result {
                Ok(answer) => last_answer = Some(answer.clone()),
                Err(e) if !can_serve_past(e) => return result,
                Err(_) => {}
            }
            let cx = session.cx();
            for delivery in served.iter().filter(|d| d.reply_to().is_some()) {
                // The requester may have stopped waiting; nobody else needs the reply.
                let _ = match &result {
                    Ok(message) => cx.reply(delivery, clone_content(&message.content)),
                    Err(e) => cx.reply_error(delivery, e.to_string()),
                };
            }
        }
        Ok(last_answer.unwrap_or_else(|| Arc::new(Message::assistant(""))))
    }
}

impl Service {
    async fn serve(&self, session: &mut Session) -> Result<Arc<Message>> {
        run_until_end_turn(session, &self.turns, |_| {}).await
    }
}

/// The next queued delivery, or `None` if nothing is queued or the inbox is closed.
fn queued(session: &mut Session) -> Result<Option<Delivery>> {
    match session.try_recv() {
        Err(Error::Closed) => Ok(None),
        next => next,
    }
}

/// Errors that end serving one delivery but leave the history valid and the service able to take
/// the next delivery. Anything else ends the service.
fn can_serve_past(e: &Error) -> bool {
    matches!(
        e,
        Error::Provider(_)
            | Error::UnexpectedStop(_)
            | Error::BudgetExceeded { .. }
            | Error::Policy(_)
            | Error::UnansweredToolUses(_)
            | Error::Interrupted
    )
}
