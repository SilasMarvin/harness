//! `ToolCall` middleware that asks an [`Approver`] before each tool call runs.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::ToolCall;
use harness_core::ToolError;
use harness_core::ToolInvoke;
use harness_core::ToolValue;

/// Decides whether a tool call may run.
#[async_trait]
pub trait Approver: Send + Sync {
    /// `Ok` if `invoke` may run; otherwise the reason it may not, which the caller is shown: the
    /// model, or the tool that made the call with
    /// [`Cx::invoke_tool`](harness_core::Cx::invoke_tool). The call's tool name, input, id, and
    /// calling agent's [`Cx`](harness_core::Cx), which holds its
    /// [`tool_depth`](harness_core::Cx::tool_depth), are all on `invoke`.
    async fn approve(&self, invoke: &ToolInvoke) -> std::result::Result<(), String>;
}

/// Asks an [`Approver`] before each tool call. A denied call fails with the approver's reason, so
/// the model sees an error result and the tool never runs.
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
    async fn handle(
        &self,
        invoke: ToolInvoke,
        next: Next<ToolCall>,
    ) -> Result<ToolValue, ToolError> {
        if let Err(reason) = self.approver.approve(&invoke).await {
            return Err(ToolError::message(format!(
                "approval denied for tool `{}`: {reason}",
                invoke.name
            )));
        }
        next.run(invoke).await
    }
}
