use async_trait::async_trait;
use harness_core::Cx;
use harness_core::Message;
use harness_core::Role;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolUse;
use harness_tools::Error as ToolsError;
use schemars::JsonSchema;
use serde::Deserialize;

pub struct FinishReviewTool;

#[async_trait]
impl Tool for FinishReviewTool {
    type Input = FinishArgs;
    type Output = String;

    fn name(&self) -> &str {
        "finish_review"
    }

    fn description(&self) -> &str {
        "End your turn and return your final review summary."
    }

    async fn call(&self, input: FinishArgs, _cx: Cx) -> harness_core::Result<String, ToolError> {
        let FinishArgs { summary } = input;
        if summary.trim().is_empty() {
            return Err(ToolsError::InvalidArguments {
                message: "summary must be non-empty".into(),
            }
            .into());
        }
        Ok(format!("review complete: {summary}"))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FinishArgs {
    /// Your final review summary.
    summary: String,
}

/// Extract the summary from the agent's last assistant message
/// that called `finish_review`. Returns None if the agent never
/// called the tool (or called it with an empty `summary`).
pub fn extract_summary(last_assistant: &Message) -> Option<String> {
    if last_assistant.role != Role::Assistant {
        return None;
    }
    for block in &last_assistant.content {
        let Some(tu) = block.as_any().downcast_ref::<ToolUse>() else { continue };
        if tu.name != "finish_review" {
            continue;
        }
        let Some(summary) = tu.input.get("summary").and_then(|v| v.as_str()) else {
            continue;
        };
        let summary = summary.trim();
        if !summary.is_empty() {
            return Some(summary.to_string());
        }
    }
    None
}
