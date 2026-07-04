//! Compaction middleware for `ModelCall`. Rewrites the request view (drops older messages)
//! while keeping the full log intact.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::context::Cx;
use harness_core::error::Result;
use harness_core::middleware::InLoopMiddleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::Next;
use harness_core::middleware::Outcome;
use harness_core::provider::Request;

pub struct Compact {
    pub max_messages: usize,
}

impl Compact {
    pub fn new(max_messages: usize) -> Arc<Self> {
        Arc::new(Self { max_messages })
    }
}

#[async_trait]
impl InLoopMiddleware<ModelCall> for Compact {
    async fn handle(&self, mut req: Request, cx: Cx, next: Next<ModelCall>) -> Result<Outcome> {
        if req.messages.len() > self.max_messages {
            let drop_n = req.messages.len() - self.max_messages;
            req.messages.drain(0..drop_n);
        }
        next.run(req, cx).await
    }
}
