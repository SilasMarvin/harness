//! `ToolCall` middleware that validates tool input against the tool's JSON Schema (draft 7).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Error;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::ToolCall;
use harness_core::ToolInvoke;
use jsonschema::Validator;
use parking_lot::RwLock;
use serde_json::Value;

/// Validates each tool call's input against the tool's JSON Schema. Invalid input fails with
/// [`Error::Tool`] before the tool runs, listing every violation, one per line, each prefixed with
/// the JSON Pointer of the offending value (`/` for the whole input). A tool whose schema does not
/// compile fails every call. Calls naming no known tool pass through untouched.
///
/// Validators are compiled on first use and cached by tool name. The cached entry is recompiled
/// if a tool of the same name reports a different schema, so one instance can be shared by agents
/// whose tool sets differ.
#[derive(Default)]
pub struct SchemaValidation {
    compiled: RwLock<HashMap<String, Compiled>>,
}

struct Compiled {
    schema: Value,
    validator: Arc<Validator>,
}

impl SchemaValidation {
    /// A validator with nothing compiled yet.
    pub fn new() -> Self {
        Self::default()
    }

    fn validator(&self, name: &str, schema: Value) -> Result<Arc<Validator>> {
        if let Some(c) = self.compiled.read().get(name).filter(|c| c.schema == schema) {
            return Ok(c.validator.clone());
        }
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(&schema)
            .map_err(|e| Error::Tool(format!("tool `{name}` has an invalid schema: {e}")))?;
        let validator = Arc::new(validator);
        self.compiled
            .write()
            .insert(name.to_string(), Compiled { schema, validator: validator.clone() });
        Ok(validator)
    }
}

#[async_trait]
impl Middleware<ToolCall> for SchemaValidation {
    async fn handle(&self, invoke: ToolInvoke, next: Next<ToolCall>) -> Result<Content> {
        let Some(tool) = invoke.tools.get(&invoke.name) else {
            return next.run(invoke).await;
        };
        let validator = self.validator(&invoke.name, tool.schema())?;
        let errors: Vec<String> = validator
            .iter_errors(&invoke.input)
            .map(|e| {
                let path = e.instance_path().as_str();
                format!("- {}: {e}", if path.is_empty() { "/" } else { path })
            })
            .collect();
        if !errors.is_empty() {
            return Err(Error::Tool(format!(
                "invalid input for tool `{}`:\n{}",
                invoke.name,
                errors.join("\n")
            )));
        }
        next.run(invoke).await
    }
}
