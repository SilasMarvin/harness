//! `ToolCall` middleware that checks each tool's output with an [`OutputValidator`].

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Error;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::ToolCall;
use harness_core::ToolInvoke;

/// Decides whether a tool's output may reach the model.
pub trait OutputValidator: Send + Sync {
    /// Whether `output` from tool `name` may reach the model.
    fn validate(&self, name: &str, output: &Content) -> bool;
}

/// Checks each tool's output with an [`OutputValidator`]. Rejected output is replaced by an
/// [`Error::Tool`], so the model sees an error result instead of the output.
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
    async fn handle(&self, invoke: ToolInvoke, next: Next<ToolCall>) -> Result<Content> {
        let name = invoke.name.clone();
        let out = next.run(invoke).await?;
        if !self.validator.validate(&name, &out) {
            return Err(Error::Tool(format!("output of tool `{name}` failed validation")));
        }
        Ok(out)
    }
}
