//! Serialize-based authoring adapter for tools returning ordinary Rust data.

use std::future::Future;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Result;
use harness_core::Tool;
use harness_core::json_content;
use serde::Serialize;
use serde_json::Value;

/// A typed async function erased to the existing tool registry. Serialization produces one
/// canonical Json block; display and programmatic conversions use that same block.
pub struct JsonTool<F> {
    name: String,
    description: String,
    input_schema: Value,
    output_schema: Option<Value>,
    call: F,
}

impl<F> JsonTool<F> {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        call: F,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            output_schema: None,
            call,
        }
    }
    /// Supply a schema manually or derive one in the consumer with its chosen schema library.
    pub fn with_output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }
}

#[async_trait]
impl<F, Fut, O> Tool for JsonTool<F>
where
    F: Fn(Value, Cx) -> Fut + Send + Sync,
    Fut: Future<Output = Result<O>> + Send,
    O: Serialize + Send,
{
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema(&self) -> Value {
        self.input_schema.clone()
    }
    fn output_schema(&self) -> Option<Value> {
        self.output_schema.clone()
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<Content> {
        json_content((self.call)(input, cx).await?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harness_core::Agent;
    use harness_core::Harness;
    use harness_core::Json;
    use harness_core::ToolResult;
    use harness_core::programmatic_value;
    use harness_middleware::OutputValidator;
    use harness_middleware::ValidateOutput;
    use harness_testing::ScriptedProvider;
    use serde_json::json;

    use super::*;

    struct Accept;
    #[async_trait]
    impl OutputValidator for Accept {
        async fn validate(
            &self,
            _: &harness_core::ToolInvoke,
            _: &Content,
        ) -> std::result::Result<(), String> {
            Ok(())
        }
    }
    #[derive(Serialize)]
    struct Count {
        count: u64,
    }
    #[tokio::test]
    async fn typed_adapter_returns_one_canonical_block_through_normal_dispatch() {
        let tool =
            JsonTool::new("count", "typed", json!({"type": "object"}), |_: Value, _: Cx| async {
                Ok(Count { count: 3 })
            })
            .with_output_schema(json!({
                "type": "object",
                "required": ["count"],
                "properties": {"count": {"type": "integer"}},
                "additionalProperties": false,
            }));
        let provider =
            ScriptedProvider::builder().tool_call("t", "count", json!({})).text("done").build();
        let h =
            Harness::builder().layer_tool(Arc::new(ValidateOutput::new(Arc::new(Accept)))).build();
        let agent =
            Agent::new(provider.clone(), Arc::new(harness_policies::Chat)).tool(Arc::new(tool));
        h.spawn(agent).prompt("offline").execute().await.unwrap().join().await.unwrap();
        let req = provider.requests();
        let result = req[1].messages.last().unwrap().content[0]
            .as_any()
            .downcast_ref::<ToolResult>()
            .unwrap();
        assert_eq!(result.content.len(), 1);
        assert!(result.content[0].as_any().is::<Json>());
        assert_eq!(programmatic_value(&result.content).unwrap(), json!({"count":3}));
        h.shutdown().await;
    }
}
