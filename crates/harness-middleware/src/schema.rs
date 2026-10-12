//! `ToolCall` middleware that validates tool input, and output where declared, against the tool's
//! JSON Schemas (draft 7).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Error;
use harness_core::Image;
use harness_core::Json;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::Text;
use harness_core::ToolCall;
use harness_core::ToolInvoke;
use jsonschema::Validator;
use parking_lot::RwLock;
use serde_json::Value;
use serde_json::json;

/// Validates each tool call's input against the tool's JSON Schema. Invalid input fails with
/// [`Error::Tool`] before the tool runs, listing every violation, one per line, each prefixed with
/// the JSON Pointer of the offending value (`/` for the whole input). A tool whose schema does not
/// compile fails every call. Calls naming no known tool pass through untouched.
///
/// For a tool that declares an [`output_schema`](harness_core::DynTool::output_schema), a
/// successful call must return one [`Json`] block whose value matches it, one [`Text`] block
/// whose text, as a JSON string, does, or one [`Image`] block whose
/// `{"type": "image", "media_type", "data"}` does; anything else fails with [`Error::Tool`],
/// listing the violations the same way.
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
    schema: Value,
) -> Result<Arc<Validator>> {
    if let Some(c) = cache.read().get(name).filter(|c| c.schema == schema) {
        return Ok(c.validator.clone());
    }
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .build(&schema)
        .map_err(|e| Error::Tool(format!("tool `{name}` has an invalid {which} schema: {e}")))?;
    let validator = Arc::new(validator);
    cache.write().insert(name.to_string(), Compiled { schema, validator: validator.clone() });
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
    async fn handle(&self, invoke: ToolInvoke, next: Next<ToolCall>) -> Result<Content> {
        let Some(tool) = invoke.tools.get(&invoke.name) else {
            return next.run(invoke).await;
        };
        let name = invoke.name.clone();
        let input = validator(&self.inputs, &name, "input", tool.schema())?;
        if let Some(errors) = violations(&input, &invoke.input) {
            return Err(Error::Tool(format!("invalid input for tool `{name}`:\n{errors}")));
        }
        let output = tool
            .output_schema()
            .map(|s| validator(&self.outputs, &name, "output", s))
            .transpose()?;
        let content = next.run(invoke).await?;
        let Some(output) = output else {
            return Ok(content);
        };
        let value = match content.as_slice() {
            [block] => {
                let any = block.as_any();
                any.downcast_ref::<Json>()
                    .map(|json| json.value.clone())
                    .or_else(|| any.downcast_ref::<Text>().map(|t| Value::String(t.text.clone())))
                    .or_else(|| {
                        any.downcast_ref::<Image>().map(|image| {
                            json!({"type": "image", "media_type": image.media_type, "data": image.data})
                        })
                    })
            }
            _ => None,
        };
        // The tool has already run, so these are its faults, not the caller's to retry.
        let Some(value) = value else {
            return Err(Error::Tool(format!(
                "tool `{name}` ran, but its result is not the one text, JSON or image block its output \
                 schema declares; this is a bug in the tool"
            )));
        };
        if let Some(errors) = violations(&output, &value) {
            return Err(Error::Tool(format!(
                "tool `{name}` ran, but its result does not match its output schema; this is a \
                 bug in the tool:\n{errors}"
            )));
        }
        Ok(content)
    }
}
