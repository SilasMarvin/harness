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
#[async_trait]
pub trait OutputValidator: Send + Sync {
    /// `Ok` if `output` of the call `invoke` may reach the model; otherwise the reason it may not,
    /// which the model is shown.
    async fn validate(
        &self,
        invoke: &ToolInvoke,
        output: &Content,
    ) -> std::result::Result<(), String>;
}

/// Checks each tool's output with an [`OutputValidator`]. Rejected output is replaced by an
/// [`Error::Tool`] giving the validator's reason, so the model sees an error result instead of the
/// output. If the tool declares an output schema, also validates its
/// [`programmatic_value`](harness_core::programmatic_value) against that schema.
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
        let call = invoke.clone();
        let out = next.run(invoke).await?;
        if let Err(reason) = self.validator.validate(&call, &out).await {
            let name = call.name;
            return Err(Error::Tool(format!(
                "output of tool `{name}` failed validation: {reason}"
            )));
        }
        if let Some(schema) = call.tools.get(&call.name).and_then(|tool| tool.output_schema()) {
            let value = harness_core::programmatic_value(&out)?;
            let validator = jsonschema::options()
                .with_draft(jsonschema::Draft::Draft7)
                .build(&schema)
                .map_err(|e| Error::Tool(format!("invalid output schema: {e}")))?;
            if !validator.is_valid(&value) {
                return Err(Error::Tool(format!(
                    "programmatic output of tool `{}` failed validation",
                    call.name
                )));
            }
        }
        Ok(out)
    }
}
