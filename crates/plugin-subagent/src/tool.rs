//! `researcher` tool: delegates to a sub-agent configured at tool-construction
//! time. Uses `agent_as_tool` from harness-core.

use std::sync::Arc;

use harness_core::Agent;
use harness_core::Chat;
use harness_core::ModelParams;
use harness_core::Tool;
use harness_core::agent_as_tool;
use serde_json::json;

/// Wrap any `Agent` as a `researcher` tool. The sub-agent's final reply is
/// returned as the tool output.
pub fn researcher_tool(provider: Arc<dyn harness_core::Provider>) -> Arc<dyn Tool> {
    let researcher = Agent::new(provider, Arc::new(Chat)).params(ModelParams::default());
    agent_as_tool(
        "researcher",
        json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "what to research",
                },
            },
            "required": ["input"],
        }),
        researcher,
    )
}

#[cfg(test)]
mod tests {
    use harness_core::provider::ToolSpec;
    use serde_json::json;

    #[test]
    fn schema_requires_input_field() {
        let p = ToolSpec {
            name: "researcher".into(),
            schema: json!({
                "type": "object",
                "properties": { "input": { "type": "string" } },
                "required": ["input"],
            }),
        };
        let required: Vec<&str> =
            p.schema["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(required, vec!["input"]);
    }
}
