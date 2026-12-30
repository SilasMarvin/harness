//! Sequential delivery handling for long-lived service agents.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use harness_core::Content;
use harness_core::Delivery;
use harness_core::Error;
use harness_core::Event;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::event::CustomEvent;
use serde::Deserialize;
use serde::Serialize;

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
/// with [`reply_error`](harness_core::Cx::reply_error) holding the error the inner failed with. A
/// request whose sender stopped
/// waiting before it was served ([`Delivery::is_withdrawn`](harness_core::Delivery::is_withdrawn))
/// is skipped with [`Session::discard`].
///
/// Input the model has yet to answer when the service starts ([`Start::Pending`]), such as a
/// prompt, is served before any delivery, as a delivery is. A history with no input, ending in an
/// answer or a failed reply, or whose latest work was interrupted ([`Start::Interrupted`]), is not
/// served. Nor is restored input that only requests brought, as the [`Serving`] it recorded
/// says: their requesters were in the stopped process, so an answer would reach nobody, and a
/// requester that retries would be answered twice. Restored sends and prompts are served.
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
    delivery_content: DeliveryContent,
    batch_deliveries: bool,
}

/// Durable custom event a [`Service`] records before it appends the deliveries of one serve:
/// whether every one of them was a request. A resumed service reads it to skip restored input
/// whose requesters are gone.
#[derive(Debug, Serialize, Deserialize)]
pub struct Serving {
    /// Every delivery of the serve was a request.
    pub requests_only: bool,
}

impl CustomEvent for Serving {
    const KIND: &'static str = "harness_policies.service.serving";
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
            // A reply that stopped short, or an interrupt, was reported when the inner
            // policy failed. It is not an answer, and asking again would repeat it.
            Start::Failed(_) | Start::Interrupted => None,
            Start::Pending { new_input: false } if !restored_input_is_served(session).await? => {
                None
            }
            Start::Pending { .. } => match self.inner.run(session).await {
                Ok(answer) => Some(answer),
                Err(Error::Interrupted) if session.is_inbox_closed() => return Ok(answer(None)),
                Err(e) if can_serve_past(&e) => None,
                Err(e) => return Err(e),
            },
        };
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
            let (withdrawn, served): (Vec<_>, Vec<_>) =
                received.into_iter().partition(Delivery::is_withdrawn);
            for delivery in withdrawn {
                session.discard(delivery);
            }
            if served.is_empty() {
                continue;
            }
            let requests_only = served.iter().all(|d| d.is_request());
            session.cx().record(&Serving { requests_only }).await?;
            for delivery in &served {
                session.push(self.delivery_content.message(delivery)).await?;
            }
            let result = self.inner.run(session).await;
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

/// Whether to serve the restored input a resumed service starts with: unless the latest input
/// came from a serve of requests only. Input after an `AgentSpawned` and before any [`Serving`] or
/// assistant message is a seed.
async fn restored_input_is_served(session: &Session) -> Result<bool> {
    let mut records = session.records();
    let mut requests_only = false;
    let mut seeding = false;
    while let Some(record) = records.next().await {
        let record = record?;
        match &*record.event {
            Event::AgentSpawned(_) => seeding = true,
            Event::MessageAppended(appended) => match appended.message.role {
                Role::User if seeding => requests_only = false,
                Role::Assistant => seeding = false,
                _ => {}
            },
            _ => {
                if let Some(serving) = record.custom::<Serving>() {
                    requests_only = serving?.requests_only;
                    seeding = false;
                }
            }
        }
    }
    Ok(!requests_only)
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
            | Error::Failed(_)
            | Error::UnansweredToolUses(_)
            | Error::StaleCheckpoint
            | Error::Interrupted
    )
}
