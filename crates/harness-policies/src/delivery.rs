use harness_core::Delivery;
use harness_core::Error;
use harness_core::Message;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;

use crate::serve::record_end;

/// Builds the message a policy appends for a delivery.
#[derive(Default)]
pub(crate) struct DeliveryMessage(Option<Box<DeliveryFn>>);

type DeliveryFn = dyn Fn(&Delivery) -> Message + Send + Sync;

impl DeliveryMessage {
    pub(crate) fn new(f: impl Fn(&Delivery) -> Message + Send + Sync + 'static) -> Self {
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

    /// The hook's message for `delivery`, or by default a user message holding its content.
    fn message(&self, delivery: &Delivery) -> Message {
        match &self.0 {
            Some(f) => f(delivery),
            None => Message::new(Role::User, delivery.content().clone()),
        }
    }
}

impl std::fmt::Debug for DeliveryMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeliveryMessage").field(&self.0.is_some()).finish()
    }
}
