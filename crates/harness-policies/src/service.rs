//! Sequential delivery handling for long-lived service agents.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Delivery;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::ToolErrorKind;
use harness_core::ToolResult;
use harness_core::text_content;

use crate::DeliveryMessage;
use crate::ServeEnd;
use crate::Served;
use crate::Serving;
use crate::Start;
use crate::serve::Left;
use crate::serve::record_end;
use crate::start;

/// Serves deliveries one at a time, in the order they arrive, or all those queued together with
/// [`batch_deliveries`](Self::batch_deliveries): each becomes a user message
/// ([`delivery_message`](Self::delivery_message)), and the inner policy runs on the session to
/// answer it, as [`Chat`](crate::Chat) or [`StructuredOutput`](crate::StructuredOutput) answer a
/// prompt. The history keeps every delivery and answer.
///
/// The inner policy must not read the inbox; the service reads it, between runs of the inner. So
/// while the inner, or one of the agent's tools, waits on a request, the service serves nothing.
///
/// A request ([`Cx::request`](harness_core::Cx::request)) is answered with the inner's result, or
/// with [`reply_error`](harness_core::Cx::reply_error) holding the error the inner failed with. A
/// request whose sender stopped
/// waiting before it was served ([`Delivery::is_withdrawn`](harness_core::Delivery::is_withdrawn))
/// is skipped with [`Session::discard`].
///
/// Input the model has yet to answer when the service starts ([`Start::Pending`]), such as a
/// prompt, is served before any delivery, as a delivery is. So is a serve that was stopped after
/// the model replied: the inner goes on from that reply, and says whether it is an answer. A
/// history with no input, or whose latest serve ended in an answer, a failure that left the model
/// nothing to answer or an interrupt ([`Start::Interrupted`]), is not served. Nor is restored input
/// that only requests brought and no finished reply follows: their requesters were in the stopped
/// process, so an answer would reach nobody, and a requester that retries would be answered twice.
/// Tool calls it left [parked](harness_core::Cx::parked) are then answered with a `cancelled`
/// error. Restored sends and prompts are served. When the records leave open whether a prompt is
/// among the input, all of it is served: that takes a run that stopped before it recorded anything,
/// and a context checkpoint since.
///
/// It records a [`Serving`] when a serve begins and a [`Served`](crate::Served) when it ends, which
/// says how it ended and is how a program follows what it sent. Both survive the removal of
/// messages from a journal, and a resumed service decides by them what to serve.
///
/// A delivery whose message the history cannot hold ([`Session::push`]), such as one with a tool
/// use, fails by itself, with an [`Error::Failed`], and the others received with it are served.
///
/// Input whose serving fails does not end the service, and neither does an interrupt
/// ([`AgentHandle::interrupt`](harness_core::AgentHandle::interrupt)), whichever input it lands
/// on: a request it was serving is answered with an error reply holding [`Error::Interrupted`],
/// and the service waits for the next delivery. An interrupt that lands while its inbox is closed
/// ends it, after that reply if it was serving, without serving what is still queued: close the
/// inbox, then interrupt, to finish it now. The deliveries still queued are dropped as at any
/// finish, and their requesters fail with [`Error::NoReply`]. The errors it serves past are
/// [`Error::Provider`], [`Error::UnexpectedStop`], [`Error::BudgetExceeded`], [`Error::Failed`],
/// [`Error::UnansweredToolUses`], [`Error::StaleCheckpoint`] and [`Error::Interrupted`]. It ends
/// once its inbox is closed and drained, or on any other error, such as cancellation, shutdown, or
/// a journal failure. Its result is the last answer it gave. Cancelled while idle, it fails with
/// [`Error::Cancelled`].
pub struct Service {
    inner: Arc<dyn Policy>,
    delivery_message: DeliveryMessage,
    batch_deliveries: bool,
}

impl Service {
    /// A service that answers each delivery by running `inner`.
    pub fn new(inner: Arc<dyn Policy>) -> Self {
        Self { inner, delivery_message: DeliveryMessage::default(), batch_deliveries: false }
    }

    /// Append `f(delivery)`, a user message, for each delivery served, as to show the model who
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
        let mut last_answer = None;
        // Whether the history holds input, not only from requests, that a serve failed to answer.
        let mut owing = false;
        if let Some(result) = self.serve_start(session).await? {
            owing = is_pending(session);
            match result {
                Ok(answer) => last_answer = Some(answer),
                Err(Error::Interrupted) if session.is_inbox_closed() => return Ok(answer(None)),
                Err(e) if can_serve_past(&e) => {}
                Err(e) => return Err(e),
            }
        }
        loop {
            let mut received = match session.recv().await {
                Ok(delivery) => vec![delivery],
                Err(Error::Closed | Error::Interrupted) => break,
                Err(e) => return Err(e),
            };
            if self.batch_deliveries {
                while let Some(delivery) = queued(session)? {
                    received.push(delivery);
                }
            }
            let (withdrawn, received): (Vec<_>, Vec<_>) =
                received.into_iter().partition(Delivery::is_withdrawn);
            for delivery in withdrawn {
                session.discard(delivery);
            }
            if received.is_empty() {
                continue;
            }
            let deliveries: Vec<DeliveryId> = received.iter().map(Delivery::id).collect();
            let requests_only = !owing && received.iter().all(Delivery::is_request);
            let serving = Serving { deliveries, requests_only, at_start: false };
            session.cx().record(&serving).await?;
            let mut served = Vec::with_capacity(received.len());
            for delivery in received {
                if self.delivery_message.append(session, &delivery).await? {
                    served.push(delivery);
                }
            }
            if served.is_empty() {
                continue;
            }
            let result = self.inner.run(session).await;
            record_end(session, served.iter().map(Delivery::id).collect(), &result).await?;
            owing = !requests_only && is_pending(session);
            match &result {
                Ok(answer) => last_answer = Some(answer.clone()),
                Err(e) if !can_serve_past(e) => return result,
                Err(_) => {}
            }
            let cx = session.cx();
            for delivery in served.iter().filter(|d| d.is_request()) {
                // The requester may have stopped waiting; nobody else needs the reply.
                let _ = match &result {
                    Ok(message) => cx.reply(delivery, message.content.clone()),
                    Err(e) => cx.reply_error(delivery, e.clone()),
                };
            }
            if matches!(result, Err(Error::Interrupted)) && session.is_inbox_closed() {
                break;
            }
        }
        Ok(answer(last_answer))
    }
}

impl Service {
    /// Serve the input the service starts with, if there is any to serve, and end a serve that an
    /// earlier run was stopped in. Returns how the latest serve ended, if it is known.
    async fn serve_start(&self, session: &mut Session) -> Result<Option<Result<Arc<Message>>>> {
        let left = match session.restored_len() {
            0 => Left::default(),
            _ => Left::read(session).await?,
        };
        let open = left.open.is_some();
        let deliveries = left.open.unwrap_or_default();
        let serve = match start(session) {
            Start::NoInput => return Ok(None),
            Start::Answered(reply) if !open => return Ok((!left.rejected).then_some(Ok(reply))),
            Start::Interrupted => {
                if open {
                    record_end(session, deliveries, &Err(Error::Interrupted)).await?;
                }
                return Ok(None);
            }
            // The reply is no answer, and was reported when its serve ended.
            Start::Failed(_) if !open => return Ok(None),
            Start::Answered(_) | Start::Pending { new_input: true } => true,
            Start::Failed(_) | Start::Pending { new_input: false } => !left.requests_only,
        };
        if !serve {
            let open_calls = session.unanswered_tool_uses().into_iter().map(|call| ToolResult {
                id: call.id,
                content: text_content("cancelled"),
                is_error: true,
                error_kind: Some(ToolErrorKind::Cancelled),
            });
            let cancelled: Vec<ToolResult> = open_calls.collect();
            if !cancelled.is_empty() {
                session.push(Message::tool_results(cancelled)).await?;
            }
            session.cx().record(&Served { deliveries, end: ServeEnd::Skipped }).await?;
            return Ok(None);
        }
        let serving = Serving { deliveries, requests_only: false, at_start: true };
        session.cx().record(&serving).await?;
        let result = self.inner.run(session).await;
        record_end(session, serving.deliveries, &result).await?;
        Ok(Some(result))
    }
}

/// Whether the model has yet to answer the history.
fn is_pending(session: &Session) -> bool {
    matches!(start(session), Start::Pending { .. })
}

/// The service's result: its last answer, or an empty one.
fn answer(last: Option<Arc<Message>>) -> Arc<Message> {
    last.unwrap_or_else(|| Arc::new(Message::assistant("")))
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("inner", &self.inner.name())
            .field("delivery_message", &self.delivery_message)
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
            | Error::Failed(_)
            | Error::UnansweredToolUses(_)
            | Error::StaleCheckpoint
            | Error::Interrupted
    )
}
