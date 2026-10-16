//! `ModelCall` middleware that rewrites blocks a provider cannot represent.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::ToolResult;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

type Lower = dyn Fn(&dyn Block) -> Option<Content> + Send + Sync;

/// Rewrites the blocks of every outgoing request with a function: where it returns `Some`, the
/// block is replaced by the returned blocks; where it returns `None`, the block is kept. The
/// content of each [`ToolResult`] the function keeps is rewritten the same way.
///
/// Use it to send custom block types to a provider that cannot represent them, for example a
/// citation lowered to text. Only the request is rewritten; the history and journal keep the
/// original blocks, so the agent can be resumed and the blocks lowered differently later.
pub struct LowerBlocks {
    lower: Box<Lower>,
}

impl LowerBlocks {
    /// Rewrite blocks with `lower`.
    pub fn new(lower: impl Fn(&dyn Block) -> Option<Content> + Send + Sync + 'static) -> Self {
        Self { lower: Box::new(lower) }
    }

    /// Rewrite the blocks of every message in `request`. A message with nothing to rewrite is
    /// kept as the same `Arc`. For middleware that rewrites one request of several, such as a
    /// fallback sending a request to a provider that needs blocks lowered.
    pub fn apply(&self, request: &mut ModelRequest) {
        for message in &mut request.messages {
            if let Some(content) = self.content(&message.content) {
                *message = Arc::new(Message::new(message.role, content));
            }
        }
    }

    /// `content` rewritten, or `None` if nothing in it changed.
    fn content(&self, content: &[Box<dyn Block>]) -> Option<Content> {
        let mut changed = false;
        let mut out: Content = Vec::with_capacity(content.len());
        for block in content {
            if let Some(lowered) = (self.lower)(block.as_ref()) {
                out.extend(lowered);
                changed = true;
            } else if let Some(result) = block.as_any().downcast_ref::<ToolResult>()
                && let Some(inner) = self.content(&result.content)
            {
                out.push(Box::new(ToolResult { content: inner, ..result.clone() }));
                changed = true;
            } else {
                out.push(block.clone_box());
            }
        }
        changed.then_some(out)
    }
}

#[async_trait]
impl Middleware<ModelCall> for LowerBlocks {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        self.apply(&mut req.request);
        next.run(req).await
    }
}
