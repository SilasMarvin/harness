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
