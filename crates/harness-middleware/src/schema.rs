//! `ToolCall` middleware that validates tool input and output against the tool's JSON Schemas
//! (draft 7).

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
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
use jsonschema::ValidationError;
use jsonschema::Validator;
use jsonschema::error::ValidationErrorKind;
use parking_lot::RwLock;
use percent_encoding::percent_decode_str;
use serde_json::Value;

use crate::depth::MAX_DEPTH;
use crate::depth::fits;
use crate::depth::tool_value_fits;

/// Validates each tool call's input against the input schema its [`ToolSet`] shows the model, and
/// its result against the tool's output schema. It is for a [`DynTool`] whose schemas are known
/// only at run time, which nothing else checks, and for constraints serde does not check, such as
/// `maximum` or `maxLength`: a typed [`Tool`](harness_core::Tool) already fails input that does
/// not deserialize into its input type.
///
/// Invalid input fails the call before the tool runs, listing every violation, one per line, each
/// prefixed with the JSON Pointer of the offending value (`/` for the whole input). A `null` the
/// schema rejects for a property its object does not require counts as absent, and the tool
/// receives the input as sent. A tool whose schema does not compile, or nests more than 256 levels
/// deep with its `$ref`s followed, fails every call. Calls naming no known tool pass through
/// untouched.
///
/// A successful call's result must match the tool's
/// [`output_schema`](harness_core::DynTool::output_schema), as a program calling the tool
/// receives it ([`ToolValue::to_json`]); a result that does not fails the call, listing the
/// violations the same way.
///
/// Input, results and schemas that nest more than 127 levels deep, the most `serde_json` parses,
/// fail the call too: running out of stack on one would abort the process.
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

/// The deepest schema a validator is compiled for. Compiling and validating recurse as deep as the
/// schema does, and a program that runs out of stack aborts. A debug build on a 2 MiB stack, the
/// default of a tokio worker, runs out somewhere above 384.
const MAX_SCHEMA_DEPTH: usize = 256;

fn compile(name: &str, which: &str, schema: &Value) -> Result<Arc<Validator>, ToolError> {
    if !fits(schema, MAX_DEPTH) {
        return Err(ToolError::message(format!(
            "tool `{name}` has an invalid {which} schema: it nests more than {MAX_DEPTH} levels \
             deep"
        )));
    }
    if depth(schema) > MAX_SCHEMA_DEPTH {
        return Err(ToolError::message(format!(
            "tool `{name}` has an invalid {which} schema: with its `$ref`s followed, it nests more \
             than {MAX_SCHEMA_DEPTH} levels deep"
        )));
    }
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

/// How deep `schema` nests as JSON, going on from each `$ref` into its target. A target around a
/// `$ref` to it is not entered again.
fn depth(schema: &Value) -> usize {
    enum Visit<'a> {
        Enter(&'a Value),
        Leave(&'a Value),
    }
    // What is below each value left so far, or `None` for one still being visited.
    let mut below: HashMap<*const Value, Option<usize>> = HashMap::new();
    let mut unresolved = HashSet::new();
    let mut stack = vec![Visit::Enter(schema)];
    while let Some(visit) = stack.pop() {
        match visit {
            Visit::Enter(value) => {
                if let Entry::Vacant(entry) = below.entry(value) {
                    entry.insert(None);
                    stack.push(Visit::Leave(value));
                    stack.extend(next(schema, value, &mut unresolved).map(Visit::Enter));
                }
            }
            Visit::Leave(value) => {
                let depth = next(schema, value, &mut unresolved)
                    .filter_map(|next| below.get(&std::ptr::from_ref(next)).copied().flatten())
                    .max();
                below.insert(value, Some(depth.unwrap_or(0) + 1));
            }
        }
    }
    let depth = below.get(&std::ptr::from_ref(schema)).copied().flatten().unwrap_or(0);
    // A `$ref` by `$id` could lead anywhere, once each.
    depth * (1 + unresolved.len())
}

/// The values directly in `value`, a part of the schema `root`, and the target of its `$ref`. A
/// `$ref` that is no JSON Pointer into `root` is added to `unresolved` instead.
fn next<'a>(
    root: &'a Value,
    value: &'a Value,
    unresolved: &mut HashSet<&'a str>,
) -> impl Iterator<Item = &'a Value> {
    let (items, fields) = match value {
        Value::Array(items) => (Some(items), None),
        Value::Object(fields) => (None, Some(fields)),
        _ => (None, None),
    };
    let target = value.get("$ref").and_then(Value::as_str).and_then(|reference| {
        let target = reference
            .strip_prefix('#')
            .and_then(|pointer| percent_decode_str(pointer).decode_utf8().ok())
            .and_then(|pointer| root.pointer(&pointer));
        if target.is_none() {
            unresolved.insert(reference);
        }
        target
    });
    let fields = fields.into_iter().flat_map(|fields| fields.values());
    items.into_iter().flatten().chain(fields).chain(target)
}

/// How many times [`accepts_without_nulls`] validates one input.
const MAX_TRIES: usize = 64;

/// Whether `validator` accepts `value` once some of the properties it rejects for being `null` are
/// removed.
fn accepts_without_nulls(validator: &Validator, value: &Value, tries: &mut usize) -> bool {
    if *tries == 0 {
        return false;
    }
    *tries -= 1;
    let errors: Vec<_> = validator.iter_errors(value).collect();
    errors.is_empty()
        || rejected_nulls(value, &errors).iter().any(|nulls| {
            let mut present = value.clone();
            for null in nulls {
                let (parent, _) = null.rsplit_once('/').expect("a property has a parent");
                let property = null_property(value, null).expect("a rejected null is a property");
                if let Some(Value::Object(object)) = present.pointer_mut(parent) {
                    object.remove(property);
                }
            }
            accepts_without_nulls(validator, &present, tries)
        })
}

/// The JSON Pointers of the `null` properties of `value` that `errors` are about, as alternatives:
/// all those outside a union, or else those in one way to match a union.
fn rejected_nulls(value: &Value, errors: &[ValidationError<'_>]) -> Vec<BTreeSet<String>> {
    let direct: BTreeSet<String> = errors
        .iter()
        .map(|error| error.instance_path().as_str())
        .filter(|path| null_property(value, path).is_some())
        .map(str::to_owned)
        .collect();
    if !direct.is_empty() {
        return vec![direct];
    }
    let unions = errors.iter().filter_map(|error| match error.kind() {
        ValidationErrorKind::AnyOf { context } | ValidationErrorKind::OneOfNotValid { context } => {
            Some(context)
        }
        _ => None,
    });
    unions.flatten().flat_map(|errors| rejected_nulls(value, errors)).collect()
}

/// The name of the property of an object in `value` that `path` points to, if it is `null`.
fn null_property<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    let (parent, _) = path.rsplit_once('/')?;
    let target = value.pointer(path).filter(|target| target.is_null())?;
    let object = value.pointer(parent)?.as_object()?;
    object.iter().find(|(_, v)| std::ptr::eq(*v, target)).map(|(name, _)| name.as_str())
}

#[async_trait]
impl Middleware<ToolCall> for SchemaValidation {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        let (Some(tool), Some(spec)) = (req.tools.get(&req.name), req.tools.spec(&req.name)) else {
            return next.run(req).await;
        };
        let name = req.name.clone();
        if !fits(&req.input, MAX_DEPTH) {
            // Dropping it recurses as deep as it nests.
            std::mem::forget(req.input);
            return Err(ToolError::message(format!(
                "invalid input for tool `{name}`:\n- /: it nests more than {MAX_DEPTH} levels deep"
            )));
        }
        let input = validator(&self.inputs, &name, "input", &spec.input_schema)?;
        if let Some(errors) = violations(&input, &req.input)
            && !accepts_without_nulls(&input, &req.input, &mut { MAX_TRIES })
        {
            return Err(ToolError::message(format!("invalid input for tool `{name}`:\n{errors}")));
        }
        let output = output_validator(&self.outputs, &name, &tool)?;
        let value = next.run(req).await?;
        // The tool has already run, so these are its faults, not the caller's to retry.
        if !tool_value_fits(&value, MAX_DEPTH) {
            std::mem::forget(value);
            return Err(ToolError::message(format!(
                "tool `{name}` ran, but its result nests more than {MAX_DEPTH} levels deep; this \
                 is a bug in the tool"
            )));
        }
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

#[cfg(test)]
mod tests {
    use hegel::generators as gs;
    use serde_json::json;

    use super::*;

    fn accepts(schema: &Value, input: &Value) -> bool {
        let validator = compile("t", "input", schema).unwrap();
        accepts_without_nulls(&validator, input, &mut { MAX_TRIES })
    }

    #[test]
    fn a_null_counts_as_absent_wherever_the_schema_describes_its_property() {
        let inner = json!({"type": "object", "properties": {"o": {"type": "string"}}});
        let kind = |kind: &str, required: &[&str]| {
            json!({
                "properties": {"kind": {"const": kind}, "o": {"type": "string"}, "q": {"type": "string"}},
                "required": required,
            })
        };
        for (property, input) in [
            (inner.clone(), json!({"o": null})),
            (json!({"$ref": "#/definitions/a"}), json!({"o": null})),
            (json!({"$ref": "#/definitions/b"}), json!({"o": null})),
            (json!({"$ref": "#/definitions/c%20d"}), json!({"o": null})),
            (json!({"$ref": "#/definitions/loop"}), json!({"o": null, "next": {"o": null}})),
            (json!({"allOf": [inner, {"required": []}]}), json!({"o": null})),
            (json!({"anyOf": [inner, {"type": "null"}]}), json!({"o": null})),
            (json!({"oneOf": [{"anyOf": [inner]}, {"type": "null"}]}), json!({"o": null})),
            (json!({"additionalProperties": inner}), json!({"any": {"o": null}})),
            (json!({"patternProperties": {"^a": inner}}), json!({"any": {"o": null}})),
            (json!({"items": inner}), json!([{"o": null}, {}])),
            (json!({"items": [true, inner]}), json!([1, {"o": null}])),
            (json!({"if": true, "then": inner}), json!({"o": null})),
            // Only the second branch allows leaving out `o`, and only the first `q`.
            (
                json!({"anyOf": [kind("a", &["o"]), kind("b", &["q"])]}),
                json!({"kind": "b", "o": null, "q": "x"}),
            ),
            (json!({"properties": {"a/b~c": {"type": "string"}}}), json!({"a/b~c": null})),
        ] {
            let schema = json!({
                "type": "object",
                "properties": {"p": property},
                "definitions": {
                    "a": inner,
                    "b": {"$ref": "#/definitions/a"},
                    "c d": inner,
                    "loop": {
                        "properties": {"o": {"type": "string"}, "next": {"$ref": "#/definitions/loop"}},
                    },
                },
            });
            assert!(accepts(&schema, &json!({"p": input})), "{property} rejects {input}");
        }
    }

    #[test]
    fn a_null_that_cannot_be_left_out_is_rejected() {
        let string = json!({"type": "string"});
        for (schema, input) in [
            (json!({"properties": {"a": string}, "required": ["a"]}), json!({"a": null})),
            (json!({"additionalProperties": false}), json!({"a": null})),
            (json!({"items": string}), json!([null])),
            (string.clone(), json!(null)),
            (json!({"properties": {"a": string}, "minProperties": 1}), json!({"a": null})),
            (
                json!({"properties": {"a": string, "b": string}}),
                json!({"a": null, "b": 1}),
            ),
        ] {
            assert!(!accepts(&schema, &input), "{schema} accepts {input}");
        }
    }

    /// An object of up to `depth` levels whose schema may be reached through any keyword. `true`
    /// means its input has a `null` for a required property.
    fn object(tc: &hegel::TestCase, depth: usize, definitions: &mut Value) -> (Value, Value, bool) {
        let (mut properties, mut required) = (json!({}), Vec::new());
        let (mut input, mut missing) = (json!({}), false);
        for name in ["a", "b"] {
            let is_required = tc.draw(gs::booleans());
            let is_null = tc.draw(gs::booleans());
            let (schema, value, inner_missing) = if depth > 0 && tc.draw(gs::booleans()) {
                object(tc, depth - 1, definitions)
            } else {
                (json!({"type": "integer"}), json!(1), false)
            };
            properties[name] = schema;
            input[name] = if is_null { json!(null) } else { value };
            missing |= if is_null { is_required } else { inner_missing };
            if is_required {
                required.push(name);
            }
        }
        let schema = json!({"type": "object", "properties": properties, "required": required});
        let schema = match tc.draw(gs::sampled_from(vec!["", "ref", "all", "any"])) {
            "ref" => {
                let name = format!("d{}", definitions.as_object().unwrap().len());
                definitions[&name] = schema;
                json!({"$ref": format!("#/definitions/{name}")})
            }
            "all" => json!({"allOf": [schema, {"type": "object"}]}),
            "any" => json!({"anyOf": [{"type": "string"}, schema]}),
            _ => schema,
        };
        (schema, input, missing)
    }

    #[hegel::test(test_cases = 500)]
    fn only_a_null_for_a_required_property_is_rejected(tc: hegel::TestCase) {
        let mut definitions = json!({});
        let (schema, input, missing) = object(&tc, 2, &mut definitions);
        let schema = json!({"allOf": [schema], "definitions": definitions});
        assert_eq!(accepts(&schema, &input), !missing, "{schema}\n{input}");
    }

    /// A chain of `len` definitions, each `link` around a `$ref` to the next.
    fn chain(len: usize, link: impl Fn(Value) -> Value) -> Value {
        let mut definitions = json!({});
        for i in 0..len {
            let next = json!({"$ref": format!("#/definitions/d{}", i + 1)});
            definitions[format!("d{i}")] = link(next);
        }
        definitions[format!("d{len}")] = json!({"type": "string"});
        json!({"allOf": [{"$ref": "#/definitions/d0"}], "definitions": definitions})
    }

    #[test]
    fn a_schema_too_deep_to_compile_is_refused() {
        for len in [300, 100_000] {
            let error = compile("t", "input", &chain(len, |next| next)).unwrap_err().to_string();
            assert!(error.contains("nests more than 256 levels deep"), "{error}");
        }
        // The deepest schemas that are compiled leave room on the stack.
        for link in [
            |next| next,
            |next| json!({"allOf": [next]}),
            |next| json!({"anyOf": [{"properties": {"p": {"items": {"anyOf": [next]}}}}]}),
        ] {
            let len = (1..).find(|&len| depth(&chain(len + 1, link)) > MAX_SCHEMA_DEPTH).unwrap();
            compile("t", "input", &chain(len, link)).unwrap().iter_errors(&json!({})).count();
        }
    }

    #[test]
    fn the_depth_of_a_schema_follows_its_refs() {
        assert_eq!(depth(&json!(true)), 1);
        assert_eq!(depth(&json!({"properties": {"a": {"type": "string"}}})), 4);
        let cycle = json!({"$ref": "#/definitions/a", "definitions": {"a": {"$ref": "#"}}});
        assert_eq!(depth(&cycle), 4);
        // Two `$ref`s by `$id` could each lead through the whole schema once.
        assert_eq!(depth(&json!({"allOf": [{"$ref": "x"}, {"$ref": "y"}]})), 4 * 3);
    }
}
