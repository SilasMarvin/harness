use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;

use crate::content::Message;
use crate::error::Result;
use crate::session::Session;

/// Drives a [`Session`]: decides when to call the model, when to wait for deliveries, and when the
/// agent is done.
#[async_trait]
pub trait Policy: Send + Sync {
    /// Run the agent to completion. The returned message is the agent's result, handed to
    /// [`AgentHandle::join`](crate::AgentHandle::join). The agent finishes when the outermost
    /// policy returns.
    ///
    /// Once the agent is cancelled ([`Cx::cancel_token`](crate::Cx::cancel_token)), return
    /// promptly: the call or agent that spawned it, and the runtime's shutdown, wait for it.
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>>;

    /// The name recorded in [`AgentSpawned::policy`](crate::AgentSpawned::policy). Defaults to
    /// the implementing type's name without module paths, such as `Chat` or `Logged<Chat>`. A
    /// policy wrapping another can include the inner one's name.
    fn name(&self) -> Cow<'static, str> {
        Cow::Owned(short_type_name(std::any::type_name::<Self>()))
    }
}

/// `name` with the module path of every type in it removed.
fn short_type_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut segment = String::new();
    for c in name.chars() {
        if c.is_alphanumeric() || c == '_' || c == ':' {
            segment.push(c);
        } else {
            out.push_str(last_segment(&segment));
            segment.clear();
            out.push(c);
        }
    }
    out.push_str(last_segment(&segment));
    out
}

/// The last segment of `path`, keeping a leading `::`, as in `<T as Tr>::Assoc`.
fn last_segment(path: &str) -> &str {
    match path.rfind("::") {
        Some(0) => path,
        Some(i) => &path[i + 2..],
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_type_names_drop_every_module_path() {
        assert_eq!(short_type_name("harness_policies::Chat"), "Chat");
        assert_eq!(short_type_name("a::Logged<b::c::Chat, d::E>"), "Logged<Chat, E>");
        assert_eq!(short_type_name("Plain"), "Plain");
        assert_eq!(short_type_name("<a::T as b::Tr>::Assoc"), "<T as Tr>::Assoc");
    }
}
