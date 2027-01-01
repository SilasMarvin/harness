//! `ModelCall` middleware that rewrites blocks a provider cannot represent.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Thinking;
use harness_core::ToolResult;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

type Lower = dyn Fn(&Block) -> Option<Content> + Send + Sync;

/// Rewrites the blocks of every outgoing request with a function: where it returns `Some`, the
/// block is replaced by the returned blocks; where it returns `None`, the block is kept. The
/// content of each [`ToolResult`] the function keeps is rewritten the same way.
///
/// Use it to send [custom blocks](harness_core::CustomBlock) to a provider that cannot represent
/// them, for example a citation lowered to text, or an image in a tool result to a provider that
/// takes only text there. Only the request is rewritten; the history and
/// journal keep the original blocks, so the agent can be resumed and the blocks lowered differently
/// later.
///
/// The function must do the same to the same block in every request of a conversation: a provider
/// that [binds reasoning](harness_core::without_bound_thinking) to what came before it refuses a
/// request in which that has changed. Reasoning bound to a block of its own message that is
/// rewritten is left out of the request, since the model wrote it after the original.
pub struct LowerBlocks {
    lower: Box<Lower>,
}

impl LowerBlocks {
    /// Rewrite blocks with `lower`.
    pub fn new(lower: impl Fn(&Block) -> Option<Content> + Send + Sync + 'static) -> Self {
        Self { lower: Box::new(lower) }
    }

    /// Rewrite the blocks of every message in `request`. A message with nothing to rewrite is
    /// kept as the same `Arc`. For middleware that rewrites one request of several, such as a
    /// fallback sending a request to a provider that needs blocks lowered.
    pub fn apply(&self, request: &mut ModelRequest) {
        for message in &mut request.messages {
            if let Some(content) = self.content(&message.content) {
                *message = Arc::new(message.with_content(content));
            }
        }
    }

    /// `content` rewritten, or `None` if nothing in it changed.
    fn content(&self, content: &[Block]) -> Option<Content> {
        let mut changed = false;
        // Whether what a reasoning block after this was written after has changed.
        let mut unbound = false;
        let mut out: Content = Vec::with_capacity(content.len());
        for block in content {
            let lowered = (self.lower)(block).or_else(|| match block {
                Block::ToolResult(result) => self.content(&result.content).map(|content| {
                    let (id, is_error) = (result.id.clone(), result.is_error);
                    let error_kind = result.error_kind.clone();
                    vec![Block::ToolResult(ToolResult { id, content, is_error, error_kind })]
                }),
                Block::Text(_)
                | Block::Image(_)
                | Block::Document(_)
                | Block::Json(_)
                | Block::ToolUse(_)
                | Block::Thinking(_)
                | Block::RedactedThinking(_)
                | Block::Custom(_) => None,
            });
            match lowered {
                Some(blocks) => {
                    // No signature covers whether there was other reasoning.
                    unbound |= !(is_thinking(block) && blocks.is_empty());
                    out.extend(blocks);
                    changed = true;
                }
                None if unbound && is_bound(block) => {}
                None => out.push(block.clone()),
            }
        }
        changed.then_some(out)
    }
}

fn is_thinking(block: &Block) -> bool {
    matches!(block, Block::Thinking(_) | Block::RedactedThinking(_))
}

/// Whether `block` is reasoning a provider bound to what came before it.
fn is_bound(block: &Block) -> bool {
    is_thinking(block) && block.as_thinking().is_none_or(Thinking::is_bound)
}

#[async_trait]
impl Middleware<ModelCall> for LowerBlocks {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.apply(&mut req.request);
        next.run(req).await
    }
}

#[cfg(test)]
mod tests {
    use harness_core::Message;
    use harness_core::ModelParams;
    use harness_core::Role;

    use super::*;

    #[test]
    fn only_bound_reasoning_goes_with_the_text_it_was_written_after() {
        let thought = |unbound| {
            let (text, signature) = (String::new(), Some("sig".into()));
            Block::Thinking(Thinking { text, signature, unbound, ..Default::default() })
        };
        let content = vec![Block::text("a"), thought(false), thought(true)];
        let messages = vec![Arc::new(Message::new(Role::Assistant, content))];
        let mut request = ModelRequest { messages, tools: vec![], params: ModelParams::new() };
        let lower = |block: &Block| block.as_text().map(|_| vec![Block::text("b")]);
        LowerBlocks::new(lower).apply(&mut request);
        assert_eq!(request.messages[0].content, [Block::text("b"), thought(true)]);
    }
}
