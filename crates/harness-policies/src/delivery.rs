use harness_core::Content;
use harness_core::Delivery;
use harness_core::Message;
use harness_core::Role;
use harness_core::clone_content;

/// Builds the user message a policy appends for a delivery.
#[derive(Default)]
pub(crate) struct DeliveryContent(Option<Box<DeliveryFn>>);

type DeliveryFn = dyn Fn(&Delivery) -> Content + Send + Sync;

impl DeliveryContent {
    pub(crate) fn new(f: impl Fn(&Delivery) -> Content + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    /// A user message holding the hook's content for `delivery`, or by default its content.
    pub(crate) fn message(&self, delivery: &Delivery) -> Message {
        let content = match &self.0 {
            Some(f) => f(delivery),
            None => clone_content(delivery.content()),
        };
        Message::new(Role::User, content)
    }
}

impl std::fmt::Debug for DeliveryContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeliveryContent").field(&self.0.is_some()).finish()
    }
}
