//! `ToolCall` middleware that validates tool input and output against the tool's JSON Schemas
//! (draft 7).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::ToolCall;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_core::ToolValue;
use jsonschema::Validator;
use parking_lot::RwLock;
use serde_json::Value;

/// Validates each tool call's input against the tool's JSON Schema. Invalid input fails the call
/// before the tool runs, listing every violation, one per line, each prefixed with the JSON
/// Pointer of the offending value (`/` for the whole input). A tool whose schema does not
/// compile fails every call. Calls naming no known tool pass through untouched.
///
/// A successful call's result must match the tool's
/// [`output_schema`](harness_core::DynTool::output_schema), as a program calling the tool
/// receives it ([`ToolValue::to_json`]); a result that does not fails the call, listing the
/// violations the same way.
///
/// Validators are compiled on first use and cached by tool name. The cached entry is recompiled
/// if a tool of the same name reports a different schema, so one instance can be shared by agents
/// whose tool sets differ.
#[derive(Default)]
pub struct SchemaValidation {
    inputs: RwLock<HashMap<String, Compiled>>,
    outputs: RwLock<HashMap<String, Compiled>>,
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
}

/// A validator for tool `name`'s `which` (input or output) schema.
fn validator(
    cache: &RwLock<HashMap<String, Compiled>>,
    name: &str,
    which: &str,
    schema: &Value,
) -> Result<Arc<Validator>, ToolError> {
    if let Some(c) = cache.read().get(name).filter(|c| c.schema == *schema) {
        return Ok(c.validator.clone());
    }
    let validator =
        jsonschema::options().with_draft(jsonschema::Draft::Draft7).build(schema).map_err(|e| {
            ToolError::message(format!("tool `{name}` has an invalid {which} schema: {e}"))
        })?;
    let validator = Arc::new(validator);
    let compiled = Compiled { schema: schema.clone(), validator: validator.clone() };
    cache.write().insert(name.to_string(), compiled);
    Ok(validator)
}

/// Every violation of `validator` by `value`, one per line, or `None` when it matches.
fn violations(validator: &Validator, value: &Value) -> Option<String> {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| {
            let path = e.instance_path().as_str();
            format!("- {}: {e}", if path.is_empty() { "/" } else { path })
        })
        .collect();
    (!errors.is_empty()).then(|| errors.join("\n"))
}

#[async_trait]
impl Middleware<ToolCall> for SchemaValidation {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        let (Some(tool), Some(spec)) =
            (req.tools.get(&req.name), req.tools.specs().iter().find(|s| s.name == req.name))
        else {
            return next.run(req).await;
        };
        let name = req.name.clone();
        let input = validator(&self.inputs, &name, "input", &spec.schema)?;
        if let Some(errors) = violations(&input, &req.input) {
            return Err(ToolError::message(format!("invalid input for tool `{name}`:\n{errors}")));
        }
        let output = validator(&self.outputs, &name, "output", &tool.output_schema())?;
        let value = next.run(req).await?;
        // The tool has already run, so these are its faults, not the caller's to retry.
        let json = value.to_json().map_err(|e| {
            ToolError::message(format!(
                "tool `{name}` ran, but its result cannot be serialized: {e}; this is a bug in \
                 the tool"
            ))
        })?;
        if let Some(errors) = violations(&output, &json) {
            return Err(ToolError::message(format!(
                "tool `{name}` ran, but its result does not match its output schema; this is a \
                 bug in the tool:\n{errors}"
            )));
        }
        Ok(value)
    }
}
