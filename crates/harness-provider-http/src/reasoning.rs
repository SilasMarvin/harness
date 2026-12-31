use std::sync::Arc;

use harness_core::Block;
use harness_core::Message;

/// `messages` without the reasoning that an API other than `api` wrote, as
/// [`Thinking::api`](harness_core::Thinking::api) names it. Reasoning that names no API is kept. A
/// message that held nothing else is left out, and one with nothing to leave out is shared.
pub fn without_foreign_reasoning(messages: &[Arc<Message>], api: &str) -> Vec<Arc<Message>> {
    let foreign = |block: &Block| match block {
        Block::Thinking(thinking) => thinking.api.as_deref().is_some_and(|by| by != api),
        Block::RedactedThinking(redacted) => redacted.api.as_deref().is_some_and(|by| by != api),
        _ => false,
    };
    let own = |message: &Arc<Message>| {
        if !message.content.iter().any(foreign) {
            return Some(message.clone());
        }
        let content: Vec<_> = message.content.iter().filter(|b| !foreign(b)).cloned().collect();
        (!content.is_empty()).then(|| Arc::new(message.with_content(content)))
    };
    messages.iter().filter_map(own).collect()
}

#[cfg(test)]
mod tests {
    use harness_core::RedactedThinking;
    use harness_core::Role;
    use harness_core::Thinking;

    use super::*;

    #[test]
    fn only_reasoning_another_api_wrote_is_left_out() {
        let thinking = |api: Option<&str>| {
            Block::Thinking(Thinking { api: api.map(Into::into), ..Default::default() })
        };
        let redacted = |api: Option<&str>| {
            Block::RedactedThinking(RedactedThinking { data: "x".into(), api: api.map(Into::into) })
        };
        let reply = |content| Arc::new(Message::new(Role::Assistant, content));
        let kept = [
            Arc::new(Message::user("q")),
            reply(vec![thinking(None), redacted(None)]),
            reply(vec![thinking(Some("own")), redacted(Some("own"))]),
            reply(vec![]),
        ];
        let mut messages = kept.to_vec();
        messages.push(reply(vec![thinking(Some("other")), redacted(Some("other"))]));
        messages.push(reply(vec![thinking(Some("other")), Block::text("a")]));
        let left = without_foreign_reasoning(&messages, "own");
        assert_eq!(left.len(), kept.len() + 1);
        for (left, kept) in left.iter().zip(&kept) {
            assert!(Arc::ptr_eq(left, kept));
        }
        assert_eq!(left[kept.len()], reply(vec![Block::text("a")]));
    }
}
