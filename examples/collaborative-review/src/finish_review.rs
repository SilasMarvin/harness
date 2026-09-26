use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Message;
use harness_core::Role;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolUse;
use harness_tools::ToolError;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

pub struct FinishReviewTool;

#[async_trait]
impl Tool for FinishReviewTool {
    fn name(&self) -> &str {
        "finish_review"
    }

    fn description(&self) -> &str {
        "End your turn and return your final review summary."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "summary": {
                    "type": "string",
                    "description": "Your final review summary.",
                },
            },
            "required": ["summary"],
        })
    }

    async fn call(&self, input: Value, _cx: Cx) -> Result<Content, harness_core::Error> {
        let FinishArgs { summary } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        if summary.trim().is_empty() {
            return Err(ToolError::InvalidArguments {
                message: "summary must be non-empty".into(),
            }
            .into());
        }
        Ok(vec![Box::new(Text { text: format!("review complete: {summary}") }) as Box<dyn Block>])
    }
}

#[derive(Debug, Deserialize)]
struct FinishArgs {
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
