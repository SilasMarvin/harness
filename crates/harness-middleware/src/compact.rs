//! Request-only or durable context compaction, selected by the installed layer.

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

/// Installed with `layer_context`, durably compacts during `Session::prepare_request`, retaining
/// all system messages and the latest complete user conversation. Installed with `layer_model`:
/// drops older messages from the request so it holds at most `max_messages`. Only the request is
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
    max_bytes: Option<usize>,
}

impl Compact {
    /// Keep at most `max_messages` messages in each request, subject to the rules on [`Compact`].
    pub fn new(max_messages: usize) -> Self {
        Self { max_messages, max_bytes: None }
    }

    /// Also target at most `max` serialized JSON bytes in durable context. Required system
    /// instructions, the first non-system unit, and the latest complete conversation may exceed
    /// this target. This setting
    /// applies to context layers and `checkpoint`, not request-only model layers.
    pub fn max_bytes(mut self, max: usize) -> Self {
        self.max_bytes = Some(max);
        self
    }

    /// Explicitly checkpoint context. Prefer installing this with `Agent::layer_context` and
    /// preparing requests through `Session::prepare_request` in a custom policy.
    pub async fn checkpoint(&self, session: &mut harness_core::Session) -> Result<bool> {
        let replacement = self.compact_context(session.history())?;
        if replacement.len() == session.history().len()
            && replacement.iter().zip(session.history()).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return Ok(false);
        }
        session.checkpoint_context(replacement).await?;
        Ok(true)
    }

    fn compact_context(&self, messages: &[Arc<Message>]) -> Result<Vec<Arc<Message>>> {
        let size = |messages: &[Arc<Message>]| -> Result<usize> {
            serde_json::to_vec(messages)
                .map(|v| v.len())
                .map_err(|e| harness_core::Error::Policy(format!("cannot measure context: {e}")))
        };
        let original_bytes = self.max_bytes.map(|_| size(messages)).transpose()?;
        if messages.len() <= self.max_messages
            && self.max_bytes.zip(original_bytes).is_none_or(|(max, bytes)| bytes <= max)
        {
            return Ok(messages.to_vec());
        }
        let groups = units(messages);
        let head_end = groups
            .iter()
            .position(|u| messages[u.start].role != Role::System)
            .map_or(groups.len(), |i| i + 1);
        let latest = messages
            .iter()
            .rposition(|m| m.role == Role::User)
            .unwrap_or_else(|| groups.last().map_or(0, |u| u.start));
        let required: Vec<bool> = groups
            .iter()
            .enumerate()
            .map(|(i, u)| {
                i < head_end
                    || u.end > latest
                    || messages[u.clone()].iter().any(|m| m.role == Role::System)
            })
            .collect();
        let mut keep = required.clone();
        let mut count: usize =
            groups.iter().zip(&keep).filter(|(_, k)| **k).map(|(u, _)| u.len()).sum();
        for (u, kept) in groups.iter().zip(&mut keep).rev() {
            if !*kept && count + u.len() <= self.max_messages {
                *kept = true;
                count += u.len();
            }
        }
        let render = |keep: &[bool]| {
            let count: usize =
                groups.iter().zip(keep).filter(|(_, k)| **k).map(|(u, _)| u.len()).sum();
            let omitted = messages.len() - count;
            let mut out = Vec::new();
            let mut marked = false;
            for (u, kept) in groups.iter().zip(keep) {
                if *kept {
                    out.extend_from_slice(&messages[u.clone()]);
                } else if !marked {
                    out.push(Arc::new(Message::user(format!(
                        "[{omitted} earlier messages omitted]"
                    ))));
                    marked = true;
                }
            }
            out
        };
        if let Some(max) = self.max_bytes {
            let weights: Vec<usize> = groups
                .iter()
                .map(|u| size(&messages[u.clone()]).map(|n| n - 1))
                .collect::<Result<_>>()?;
            let mut retained: usize =
                weights.iter().zip(&keep).filter(|(_, k)| **k).map(|(n, _)| *n).sum();
            for i in 0..keep.len() {
                let omitted = messages.len() - count;
                let marker = if omitted == 0 {
                    0
                } else {
                    size(&[Arc::new(Message::user(format!(
                        "[{omitted} earlier messages omitted]"
                    )))])?
                        - 1
                };
                if retained + marker + 1 <= max {
                    break;
                }
                if keep[i] && !required[i] {
                    keep[i] = false;
                    retained -= weights[i];
                    count -= groups[i].len();
                }
            }
        }
        let out = render(&keep);
        // Replacing only an existing marker must not create checkpoint churn.
        if out.len() >= messages.len() {
            let shrinks_bytes = match original_bytes {
                Some(bytes) => size(&out)? < bytes,
                None => false,
            };
            if !shrinks_bytes {
                return Ok(messages.to_vec());
            }
        }
        Ok(out)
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

/// Durable compaction retains every system message and the latest user/tool conversation,
/// even when these exceed the budget. The omission marker is outside the message budget.
#[async_trait]
impl Middleware<harness_core::ContextUpdate> for Compact {
    async fn handle(
        &self,
        mut req: harness_core::ContextUpdateReq,
        next: Next<harness_core::ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        req.messages = self.compact_context(&req.messages)?;
        next.run(req).await
    }
}

#[cfg(test)]
mod durable_tests {
    use harness_core::ToolResult;
    use harness_core::ToolUse;
    use harness_core::text_content;

    use super::*;

    #[test]
    fn byte_trimming_drops_old_tool_units_and_keeps_latest_parallel_results() {
        let calls = |prefix: &str| {
            Arc::new(Message::new(
                Role::Assistant,
                vec![
                    Box::new(ToolUse {
                        id: format!("{prefix}a"),
                        name: "tool".into(),
                        input: serde_json::json!({}),
                    }),
                    Box::new(ToolUse {
                        id: format!("{prefix}b"),
                        name: "tool".into(),
                        input: serde_json::json!({}),
                    }),
                ],
            ))
        };
        let results = |prefix: &str| {
            Arc::new(Message::tool_results(vec![
                Box::new(ToolResult {
                    id: format!("{prefix}a"),
                    content: text_content("large".repeat(1000)),
                    is_error: false,
                }),
                Box::new(ToolResult {
                    id: format!("{prefix}b"),
                    content: text_content("result"),
                    is_error: false,
                }),
            ]))
        };
        let history = vec![
            Arc::new(Message::system("trusted")),
            Arc::new(Message::user("task")),
            calls("old"),
            results("old"),
            Arc::new(Message::user("latest")),
            calls("new"),
            results("new"),
        ];
        let out = Compact::new(100).max_bytes(1).compact_context(&history).unwrap();
        assert!(out.iter().all(|m| !Arc::ptr_eq(m, &history[2]) && !Arc::ptr_eq(m, &history[3])));
        assert!(out[out.len() - 3..].iter().zip(&history[4..]).all(|(a, b)| Arc::ptr_eq(a, b)));
        harness_testing::check_tool_pairing(&out).unwrap();
        let without_user = vec![
            Arc::new(Message::system("trusted")),
            Arc::new(Message::assistant("head")),
            Arc::new(Message::assistant("old")),
            Arc::new(Message::assistant("old")),
            calls("last"),
            results("last"),
        ];
        let out = Compact::new(1).compact_context(&without_user).unwrap();
        assert!(
            out[out.len() - 2..].iter().zip(&without_user[4..]).all(|(a, b)| Arc::ptr_eq(a, b))
        );
        harness_testing::check_tool_pairing(&out).unwrap();
    }
}
