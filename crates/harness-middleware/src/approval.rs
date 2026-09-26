//! `ToolCall` middleware that asks an [`Approver`] before each tool call runs.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Error;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::ToolCall;
use harness_core::ToolInvoke;
use serde_json::Value;

/// Decides whether a tool call may run.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Whether the call to tool `name` with `input` may run.
    async fn approve(&self, name: &str, input: &Value) -> bool;
}

/// Asks an [`Approver`] before each tool call. A denied call fails with [`Error::Tool`], so the
/// model sees an error result and the tool never runs.
pub struct Approval {
    approver: Arc<dyn Approver>,
}

impl Approval {
    /// Gate every tool call on `approver`.
    pub fn new(approver: Arc<dyn Approver>) -> Self {
        Self { approver }
    }
}

#[async_trait]
impl Middleware<ToolCall> for Approval {
    async fn handle(&self, invoke: ToolInvoke, next: Next<ToolCall>) -> Result<Content> {
        if !self.approver.approve(&invoke.name, &invoke.input).await {
            return Err(Error::Tool(format!("approval denied for tool `{}`", invoke.name)));
        }
        next.run(invoke).await
    }
}
