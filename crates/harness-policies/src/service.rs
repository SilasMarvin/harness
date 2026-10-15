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
use crate::start;

/// Serves deliveries one at a time, in the order they arrive, or all those queued together with
/// [`batch_deliveries`](Self::batch_deliveries): each becomes a user message
/// ([`delivery_content`](Self::delivery_content)), and the inner policy runs on the session to
/// answer it, as [`Chat`](crate::Chat) or [`StructuredOutput`](crate::StructuredOutput) answer a
/// prompt. The history keeps every delivery and answer.
///
/// The inner policy must not read the inbox; the service reads it, between runs of the inner. So
/// while the inner, or one of the agent's tools, waits on a request, the service serves nothing.
///
/// A request ([`Cx::request`](harness_core::Cx::request)) is answered with the inner's result, or
/// with [`reply_error`](harness_core::Cx::reply_error) if it fails. A request whose sender stopped
/// waiting before it was served ([`Delivery::is_withdrawn`](harness_core::Delivery::is_withdrawn))
/// is skipped with [`Session::discard`].
///
/// Input the model has yet to answer when the service starts ([`Start::Pending`]), such as a
/// prompt, is served before any delivery, as a delivery is. A history with no input, ending in an
/// answer or a failed reply, or whose latest work was interrupted ([`Start::Interrupted`]), is not
/// served.
///
/// Input whose serving fails does not end the service, and neither does an interrupt
/// ([`AgentHandle::interrupt`](harness_core::AgentHandle::interrupt)), whichever input it lands
/// on: a request it was serving is answered with an error reply, and the service waits for the
/// next delivery. An interrupt that lands while its inbox is closed ends it after that reply,
/// without serving what is still queued: close the inbox, then interrupt, to finish it now. The
/// deliveries still queued are dropped as at any finish, and their requesters fail with
/// [`Error::NoReply`]. The errors it serves past are [`Error::Provider`],
/// [`Error::UnexpectedStop`], [`Error::BudgetExceeded`], [`Error::Policy`],
/// [`Error::UnansweredToolUses`] and [`Error::Interrupted`]. It ends once its inbox is closed and
/// drained, or on any other error, such as cancellation, shutdown, or a journal failure. Its result
/// is the last answer it gave. Cancelled while idle, it fails with [`Error::Cancelled`].
pub struct Service {
    inner: Arc<dyn Policy>,
    delivery_content: DeliveryContent,
    batch_deliveries: bool,
}

impl Service {
    /// A service that answers each delivery by running `inner`.
    pub fn new(inner: Arc<dyn Policy>) -> Self {
        Self { inner, delivery_content: DeliveryContent::default(), batch_deliveries: false }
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

    /// Serve every delivery queued when the service takes one together, in one run of the inner
    /// policy: each is appended as a user message, in the order they arrived, before the inner
    /// runs, and every request among them is answered with that run's result or error.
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
            // A reply that stopped short, or an interrupt, was reported when its turn failed. It
            // is not an answer, and asking again would repeat the turn.
            Start::Failed(_) | Start::Interrupted => None,
            Start::Pending { .. } => match self.inner.run(session).await {
                Ok(answer) => Some(answer),
                Err(Error::Interrupted) if session.inbox_closed() => return Ok(answer(None)),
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
            let result = self.inner.run(session).await;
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
            if matches!(result, Err(Error::Interrupted)) && session.inbox_closed() {
                break;
            }
        }
        Ok(answer(last_answer))
    }
}

/// The service's result: its last answer, or an empty one.
fn answer(last: Option<Arc<Message>>) -> Arc<Message> {
    last.unwrap_or_else(|| Arc::new(Message::assistant("")))
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("inner", &self.inner.name())
            .field("delivery_content", &self.delivery_content)
            .field("batch_deliveries", &self.batch_deliveries)
            .finish()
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
