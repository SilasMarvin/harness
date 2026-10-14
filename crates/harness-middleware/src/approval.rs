//! `ToolCall` middleware that asks an [`Approver`] before each tool call runs.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::ToolCall;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_core::ToolValue;

/// An [`Approver`]'s answer for one tool call.
#[derive(Debug)]
pub enum Decision {
    /// The call runs.
    Approve,
    /// The call does not run and fails with this text, which the caller is shown as it is: the
    /// model, or the tool that made the call with
    /// [`Cx::invoke_tool`](harness_core::Cx::invoke_tool).
    Deny(String),
    /// The approver could not decide, as when it was cancelled. The call does not run and fails
    /// with this error as a tool fails with it: [`Error::Cancelled`] and [`Error::ShutDown`]
    /// stop it, and anything else fails it with the error's message.
    Fail(Error),
}

/// Decides whether a tool call may run.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Whether `req` may run. The call's tool name, input, id, and calling agent's
    /// [`Cx`](harness_core::Cx), which holds its [`tool_depth`](harness_core::Cx::tool_depth), are
    /// all on `req`.
    async fn approve(&self, req: &ToolCallReq) -> Decision;
}

/// Asks an [`Approver`] before each tool call, and runs the call only if it is approved; see
/// [`Decision`].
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
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        match self.approver.approve(&req).await {
            Decision::Approve => next.run(req).await,
            Decision::Deny(text) => Err(ToolError::message(text)),
            Decision::Fail(e) => Err(e.into()),
        }
    }
}
