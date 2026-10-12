use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::content::Content;
use crate::context::Cx;
use crate::error::Result;
use crate::provider::ToolSpec;

/// A function the model can call.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The name the model calls the tool by. Unique within an agent.
    fn name(&self) -> &str;
    /// What the tool does and when to use it, shown to the model.
    fn description(&self) -> &str;
    /// JSON Schema for the tool's input.
    fn schema(&self) -> Value;
    /// JSON Schema for the value a successful call returns as one [`Json`](crate::Json) block,
    /// for programs that call the tool and read that value. `None`, the default, promises
    /// nothing about the result.
    fn output_schema(&self) -> Option<Value> {
        None
    }
    /// Run the tool. An error becomes an error result shown to the model.
    async fn call(&self, input: Value, cx: Cx) -> Result<Content>;
}

/// Tools looked up by name: an agent's, or any set passed to
/// [`Cx::invoke_tool`](crate::Cx::invoke_tool).
pub struct ToolSet {
    inner: Vec<Arc<dyn Tool>>,
    specs: Vec<ToolSpec>,
}

impl ToolSet {
    /// A set holding `tools`.
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        let specs = tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                schema: t.schema(),
            })
            .collect();
        Self { inner: tools, specs }
    }

    /// Every tool's [`ToolSpec`], in the order the tools were given.
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// The tool named `name`.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.inner.iter().find(|t| t.name() == name).cloned()
    }
}
