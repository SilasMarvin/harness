use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::content::Content;
use crate::context::Cx;
use crate::error::Result;
use crate::provider::ToolSpec;

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn schema(&self) -> Value;
    async fn call(&self, input: Value, cx: Cx) -> Result<Content>;
}

pub struct ToolSet {
    inner: Vec<Arc<dyn Tool>>,
    specs: Vec<ToolSpec>,
    #[cfg(feature = "schema-validation")]
    compiled: Vec<(String, Option<jsonschema::Validator>)>,
}

impl ToolSet {
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Self {
        let mut specs = Vec::with_capacity(tools.len());
        #[cfg(feature = "schema-validation")]
        let mut compiled = Vec::with_capacity(tools.len());
        for t in &tools {
            let name = t.name().to_string();
            let schema = t.schema();
            specs.push(ToolSpec { name: name.clone(), schema: schema.clone() });
            #[cfg(feature = "schema-validation")]
            compiled.push({
                let compiled =
                    jsonschema::options().with_draft(jsonschema::Draft::Draft7).build(&schema).ok();
                (name, compiled)
            });
        }
        Self {
            inner: tools,
            specs,
            #[cfg(feature = "schema-validation")]
            compiled,
        }
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.inner.iter().find(|t| t.name() == name).cloned()
    }

    #[cfg(feature = "schema-validation")]
    pub fn validate(&self, name: &str, input: &Value) -> Result<()> {
        let entry = self.compiled.iter().find(|(n, _)| n == name);
        let Some((_, Some(validator))) = entry else {
            return Ok(());
        };
        if !validator.is_valid(input) {
            let msg = validator
                .iter_errors(input)
                .next()
                .map(|e| format!("schema validation failed: {e}"))
                .unwrap_or_else(|| "schema validation failed".to_string());
            return Err(crate::error::Error::Schema(msg));
        }
        Ok(())
    }

    #[cfg(not(feature = "schema-validation"))]
    pub fn validate(&self, _name: &str, _input: &Value) -> Result<()> {
        Ok(())
    }
}

pub fn agent_as_tool(
    name: impl Into<String>,
    schema: Value,
    agent: crate::runtime::Agent,
) -> Arc<dyn Tool> {
    Arc::new(AgentTool { name: name.into(), schema, agent })
}

struct AgentTool {
    name: String,
    schema: Value,
    agent: crate::runtime::Agent,
}

#[async_trait]
impl Tool for AgentTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn schema(&self) -> Value {
        self.schema.clone()
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<Content> {
        let prompt = match input {
            Value::String(s) => s,
            other => other.to_string(),
        };
        let handle =
            cx.spawn(self.agent.clone(), crate::spawn::Seed::Prompt(prompt)).execute().await?;
        let message = handle.join().await?;
        Ok(message.content.iter().map(|b| b.clone_box()).collect())
    }
}
