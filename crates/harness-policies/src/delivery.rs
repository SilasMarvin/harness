use harness_core::Content;
use harness_core::Delivery;
use harness_core::Error;
use harness_core::Message;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;

use crate::serve::record_end;

/// Builds the user message a policy appends for a delivery.
#[derive(Default)]
pub(crate) struct DeliveryContent(Option<Box<DeliveryFn>>);

type DeliveryFn = dyn Fn(&Delivery) -> Content + Send + Sync;

impl DeliveryContent {
    pub(crate) fn new(f: impl Fn(&Delivery) -> Content + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    /// Append the message for `delivery` and return true. If the history cannot hold it, end the
    /// serve of `delivery` with that error, reply with it to a request, and return false.
    pub(crate) async fn append(&self, session: &mut Session, delivery: &Delivery) -> Result<bool> {
        let refused = match session.push(self.message(delivery)).await {
            Ok(()) => return Ok(true),
            Err(e @ Error::Failed(_)) => e,
            Err(e) => return Err(e),
        };
        record_end(session, vec![delivery.id()], &Err(refused.clone())).await?;
        if delivery.is_request() {
            // The requester may have stopped waiting; nobody else needs the reply.
            let _ = session.cx().reply_error(delivery, refused);
        }
        Ok(false)
    }

    /// A user message holding the hook's content for `delivery`, or by default its content.
    fn message(&self, delivery: &Delivery) -> Message {
        let content = match &self.0 {
            Some(f) => f(delivery),
            None => delivery.content().clone(),
        };
        Message::new(Role::User, content)
    }
}

impl std::fmt::Debug for DeliveryContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeliveryContent").field(&self.0.is_some()).finish()
    }
}
