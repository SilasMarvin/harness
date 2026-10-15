//! `ToolCall` middleware that validates tool input and output against the tool's JSON Schemas
//! (draft 7).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Weak;

use async_trait::async_trait;
use harness_core::DynTool;
use harness_core::Result;
use harness_core::ToolError;
use harness_core::ToolValue;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use jsonschema::Validator;
use parking_lot::RwLock;
use serde_json::Value;

/// Validates each tool call's input against the input schema its [`ToolSet`] shows the model, and
/// its result against the tool's output schema. It is for a [`DynTool`] whose schemas are known
/// only at run time, which nothing else checks, and for constraints serde does not check, such as
/// `maximum` or `maxLength`: a typed [`Tool`](harness_core::Tool) already fails input that does
/// not deserialize into its input type.
///
/// Invalid input fails the call before the tool runs, listing every violation, one per line, each
/// prefixed with the JSON Pointer of the offending value (`/` for the whole input). A `null` for a
/// property its object does not require counts as absent, and the tool receives the input as
/// sent. A tool whose schema does not compile fails every call. Calls naming no known tool pass
/// through untouched.
///
/// A successful call's result must match the tool's
/// [`output_schema`](harness_core::DynTool::output_schema), as a program calling the tool
/// receives it ([`ToolValue::to_json`]); a result that does not fails the call, listing the
/// violations the same way.
///
/// Validators are compiled on first use and cached by tool name. A tool of the same name with a
/// different schema gets its own validator, so one instance can be shared by agents whose tool
/// sets differ.
///
/// [`ToolSet`]: harness_core::ToolSet
pub struct SchemaValidation {
    inputs: RwLock<HashMap<String, Compiled>>,
    outputs: RwLock<HashMap<String, Output>>,
}

struct Compiled {
    schema: Value,
    validator: Arc<Validator>,
}

/// An output validator and the tool it was last used for, whose schema it need not ask for again.
/// Holding the `Weak` keeps the tool's address from being reused while the entry stands.
struct Output {
    tool: Weak<dyn DynTool>,
    compiled: Compiled,
}

impl SchemaValidation {
    /// A validator with nothing compiled yet.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self { inputs: RwLock::default(), outputs: RwLock::default() }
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
    let validator = compile(name, which, schema)?;
    let compiled = Compiled { schema: schema.clone(), validator: validator.clone() };
    cache.write().insert(name.to_string(), compiled);
    Ok(validator)
}

/// A validator for the output schema of `tool`, named `name`.
fn output_validator(
    cache: &RwLock<HashMap<String, Output>>,
    name: &str,
    tool: &Arc<dyn DynTool>,
) -> Result<Arc<Validator>, ToolError> {
    let same_tool = |o: &&Output| std::ptr::addr_eq(o.tool.as_ptr(), Arc::as_ptr(tool));
    if let Some(o) = cache.read().get(name).filter(same_tool) {
        return Ok(o.compiled.validator.clone());
    }
    let schema = tool.output_schema();
    let cached = cache
        .read()
        .get(name)
        .filter(|o| o.compiled.schema == schema)
        .map(|o| o.compiled.validator.clone());
    let validator = match cached {
        Some(validator) => validator,
        None => compile(name, "output", &schema)?,
    };
    let compiled = Compiled { schema, validator: validator.clone() };
    cache.write().insert(name.to_string(), Output { tool: Arc::downgrade(tool), compiled });
    Ok(validator)
}

fn compile(name: &str, which: &str, schema: &Value) -> Result<Arc<Validator>, ToolError> {
    let validator = jsonschema::options().with_draft(jsonschema::Draft::Draft7).build(schema);
    let validator = validator.map_err(|e| {
        ToolError::message(format!("tool `{name}` has an invalid {which} schema: {e}"))
    })?;
    Ok(Arc::new(validator))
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

/// Remove from `value` each `null` property that `schema` declares but does not require, at every
/// depth `schema` describes. `root` resolves local `$ref`s.
fn drop_optional_nulls(root: &Value, schema: &Value, value: &mut Value) {
    let schema = match schema.get("$ref").and_then(Value::as_str) {
        Some(pointer) => match pointer.strip_prefix('#').and_then(|p| root.pointer(p)) {
            Some(target) => target,
            None => return,
        },
        None => schema,
    };
    match value {
        Value::Object(object) => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            let required = schema.get("required").and_then(Value::as_array);
            let required = |key: &str| required.is_some_and(|r| r.iter().any(|k| k == key));
            object
                .retain(|key, v| !(v.is_null() && properties.contains_key(key) && !required(key)));
            for (key, v) in object.iter_mut() {
                if let Some(property) = properties.get(key) {
                    drop_optional_nulls(root, property, v);
                }
            }
        }
        Value::Array(items) => {
            if let Some(item) = schema.get("items") {
                for v in items {
                    drop_optional_nulls(root, item, v);
                }
            }
        }
        _ => {}
    }
}

#[async_trait]
impl Middleware<ToolCall> for SchemaValidation {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        let (Some(tool), Some(spec)) = (req.tools.get(&req.name), req.tools.spec(&req.name)) else {
            return next.run(req).await;
        };
        let name = req.name.clone();
        let input = validator(&self.inputs, &name, "input", &spec.input_schema)?;
        if let Some(errors) = violations(&input, &req.input) {
            let mut present = req.input.clone();
            drop_optional_nulls(&spec.input_schema, &spec.input_schema, &mut present);
            if violations(&input, &present).is_some() {
                return Err(ToolError::message(format!(
                    "invalid input for tool `{name}`:\n{errors}"
                )));
            }
        }
        let output = output_validator(&self.outputs, &name, &tool)?;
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
