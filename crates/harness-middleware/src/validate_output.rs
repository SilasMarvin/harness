//! `ToolCall` middleware that checks each tool's output with an [`OutputValidator`].

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::ToolCall;
use harness_core::ToolError;
use harness_core::ToolInvoke;
use harness_core::ToolValue;

/// Decides whether a tool's output may reach its caller: the model, or the tool that made the
/// call with [`Cx::invoke_tool`](harness_core::Cx::invoke_tool).
#[async_trait]
pub trait OutputValidator: Send + Sync {
    /// `Ok` if `output` of the call `invoke` may reach its caller; otherwise the reason it may
    /// not, which the caller is shown.
    async fn validate(
        &self,
        invoke: &ToolInvoke,
        output: &ToolValue,
    ) -> std::result::Result<(), String>;
}

/// Checks each tool's output with an [`OutputValidator`]. Rejected output is replaced by a
/// failure giving the validator's reason, so the model sees an error result instead of the
/// output.
pub struct ValidateOutput {
    validator: Arc<dyn OutputValidator>,
}

impl ValidateOutput {
    /// Check every tool output with `validator`.
    pub fn new(validator: Arc<dyn OutputValidator>) -> Self {
        Self { validator }
    }
}

#[async_trait]
impl Middleware<ToolCall> for ValidateOutput {
    async fn handle(
        &self,
        invoke: ToolInvoke,
        next: Next<ToolCall>,
    ) -> Result<ToolValue, ToolError> {
        let call = invoke.clone();
        let out = next.run(invoke).await?;
        if let Err(reason) = self.validator.validate(&call, &out).await {
            let name = call.name;
            return Err(ToolError::message(format!(
                "output of tool `{name}` failed validation: {reason}"
            )));
        }
        Ok(out)
    }
}
