use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;

/// Tool named `echo` that takes a string `text` and returns `echoed: {text}`.
pub struct EchoTool;

/// [`EchoTool`]'s input.
#[derive(Deserialize, JsonSchema)]
pub struct EchoInput {
    /// The text to echo.
    pub text: String,
}

impl Tool for EchoTool {
    type Input = EchoInput;
    type Output = String;

    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo the given text back."
    }

    async fn call(&self, input: EchoInput, _cx: Cx) -> harness_core::Result<String, ToolError> {
        Ok(format!("echoed: {}", input.text))
    }
}
