//! `ModelCall` middleware that bounds the number of messages sent to the model.

use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Role;
use harness_core::Text;

/// Drops older messages from the request so it holds at most `max_messages`. Only the request is
/// rewritten; the agent's history and journal keep every message.
///
/// The request keeps its head (the leading system messages and the first message after them,
/// normally the task prompt) and the longest run of most recent messages that fits. The head counts
/// toward `max_messages`: with a system prompt and a task prompt, `Compact::new(4)` keeps the two
/// most recent messages. Messages are dropped in whole units: an assistant message that uses tools
/// is kept or dropped together with the tool messages answering it, and the retained run never
/// starts with a tool message. The head and the most recent unit are always kept, so a request
/// whose head and last unit alone exceed `max_messages` is sent with just those.
///
/// When anything is dropped, the model is told: a user message reading
/// `[N earlier messages omitted]` follows the head. It is not counted toward `max_messages`, and
/// the head is sent unchanged, so a provider's prompt cache of it still applies.
#[derive(Debug)]
pub struct Compact {
    max_messages: usize,
}

impl Compact {
    /// Keep at most `max_messages` messages in each request, subject to the rules on [`Compact`].
    pub fn new(max_messages: usize) -> Self {
        Self { max_messages }
    }

    fn compact(&self, messages: &[Arc<Message>]) -> Vec<Arc<Message>> {
        if messages.len() <= self.max_messages {
            return messages.to_vec();
        }
        let units = units(messages);
        let head_len = units.iter().position(|u| messages[u.start].role != Role::System);
        let head_len = head_len.map_or(units.len(), |first_non_system| first_non_system + 1);
        let (head, rest) = units.split_at(head_len);

        let mut kept = head.iter().map(Range::len).sum::<usize>();
        let mut tail_start = rest.len();
        for (i, unit) in rest.iter().enumerate().rev() {
            if i + 1 < rest.len() && kept + unit.len() > self.max_messages {
                break;
            }
            kept += unit.len();
            tail_start = i;
        }
        // `units` attaches every answered tool message to its assistant message, so a unit that
        // starts with a tool message answers nothing in the request.
        let tail = rest[tail_start..].iter().skip_while(|u| messages[u.start].role == Role::Tool);
        let mut out: Vec<Arc<Message>> =
            head.iter().flat_map(|u| messages[u.clone()].iter().cloned()).collect();
        let tail: Vec<Arc<Message>> =
            tail.flat_map(|u| messages[u.clone()].iter().cloned()).collect();
        let omitted = messages.len() - out.len() - tail.len();
        if omitted > 0 {
            let marker = Text { text: format!("[{omitted} earlier messages omitted]") };
            out.push(Arc::new(Message::new(Role::User, vec![Box::new(marker)])));
        }
        out.extend(tail);
        out
    }
}

/// Splits `messages` into index ranges that must be kept or dropped whole: an assistant message
/// with tool uses together with the tool messages that follow it, and every other message alone.
fn units(messages: &[Arc<Message>]) -> Vec<Range<usize>> {
    let mut units = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let start = i;
        i += 1;
        if messages[start].role == Role::Assistant && !messages[start].tool_uses().is_empty() {
            while i < messages.len() && messages[i].role == Role::Tool {
                i += 1;
            }
        }
        units.push(start..i);
    }
    units
}

#[async_trait]
impl Middleware<ModelCall> for Compact {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        req.request.messages = self.compact(&req.request.messages);
        next.run(req).await
    }
}
