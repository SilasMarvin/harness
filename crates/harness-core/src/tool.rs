use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::content::Block;
use crate::content::Content;
use crate::content::Image;
use crate::content::Json;
use crate::content::Text;
use crate::content::block_type;
use crate::context::Cx;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::provider::ToolSpec;

/// A function the model can call, over Rust types. Its input and output schemas are derived from
/// [`Input`](Self::Input) and [`Output`](Self::Output), so they always match what the tool
/// accepts and returns. Every `Tool` is a [`DynTool`], which is what agents and
/// [`ToolSet`]s hold.
///
/// The model sees those schemas, including each field's description, which is its `///` doc
/// comment: write them for the model, and use `//` for notes it should not see.
/// `#[schemars(description = "…")]` gives a field a description other than its doc comment.
///
/// This is how to write a typed tool; implement [`DynTool`] directly only for a tool whose schemas
/// are known only at run time. Implement [`call`](Self::call) as a plain `async fn`, without
/// `#[async_trait]` (unlike [`DynTool`]), whose future must be `Send`. With both traits in scope,
/// a method both declare is ambiguous (E0034): write `Tool::schema(&tool)`, not `tool.schema()`.
///
/// ```
/// # use harness_core::{Cx, Result, Tool, ToolError};
/// # use schemars::JsonSchema;
/// # use serde::{Deserialize, Serialize};
/// #[derive(Deserialize, JsonSchema)]
/// struct Add {
///     a: i64,
///     b: i64,
/// }
///
/// #[derive(Serialize, JsonSchema)]
/// struct Sum {
///     sum: i64,
/// }
///
/// struct Adder;
///
/// impl Tool for Adder {
///     type Input = Add;
///     type Output = Sum;
///     fn name(&self) -> &str {
///         "add"
///     }
///     fn description(&self) -> &str {
///         "Add two integers."
///     }
///     async fn call(&self, input: Add, _cx: Cx) -> Result<Sum, ToolError> {
///         Ok(Sum { sum: input.a + input.b })
///     }
/// }
/// ```
pub trait Tool: Send + Sync + 'static {
    /// What the model passes, which must deserialize from a JSON object: model APIs take only an
    /// object as a tool's input, so a tool without arguments takes [`Empty`], not `()`.
    /// Arguments that do not deserialize into it fail the call with an error result reading
    /// `invalid arguments: …`, before [`call`](Self::call) runs.
    type Input: DeserializeOwned + JsonSchema + Send + 'static;
    /// What a successful call returns.
    type Output: ToolOutput;

    /// The name the model calls the tool by. Unique within an agent: a [`ToolSet`] refuses two
    /// tools with one name.
    fn name(&self) -> &str;
    /// What the tool does and when to use it, shown to the model.
    fn description(&self) -> &str;
    /// JSON Schema for the input, shown to the model: [`Input`](Self::Input)'s by default.
    /// Override it to add what only this instance knows, such as a configured maximum, without
    /// admitting input that [`Input`](Self::Input) rejects.
    fn schema(&self) -> Value {
        input_schema_for::<Self::Input>()
    }
    /// Run the tool. A [`ToolError::Failed`] is the error result its caller sees: the model, or
    /// a tool that called it with [`Cx::invoke_tool`].
    fn call(
        &self,
        input: Self::Input,
        cx: Cx,
    ) -> impl Future<Output = Result<Self::Output, ToolError>> + Send;
}

/// The input of a tool that takes no arguments: an empty JSON object. It rejects unknown fields,
/// so a call that passes any argument fails with `invalid arguments: …`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

/// What a tool returns, and what a failed call shows. The model sees it as content blocks, and a
/// program calling the tool receives it as [`to_json`](Self::to_json) gives it, which the tool's
/// [`output_schema`](DynTool::output_schema) describes.
#[derive(Debug)]
pub enum ToolValue {
    /// A JSON value. A string becomes a text block holding the string itself; any other value
    /// becomes a JSON block, which providers send to the model as compact JSON text. A program
    /// receives the value unchanged.
    Json(Value),
    /// A content block, such as an [`Image`], shown to the model as it is. A program receives
    /// its serialized form, such as `{"type": "image", "media_type", "data"}`.
    Block(Box<dyn Block>),
    /// Several parts, shown to the model in order. A program receives them as an array.
    Parts(Vec<Part>),
}

/// One part of a [`ToolValue::Parts`], read as the variant of the same name.
#[derive(Debug)]
pub enum Part {
    /// A JSON value, as [`ToolValue::Json`].
    Json(Value),
    /// A content block, as [`ToolValue::Block`].
    Block(Box<dyn Block>),
}

impl ToolValue {
    /// A string value, shown to the model as text.
    pub fn text(text: impl Into<String>) -> Self {
        ToolValue::Json(Value::String(text.into()))
    }

    /// A content block, shown to the model as it is.
    pub fn block(block: impl Block) -> Self {
        ToolValue::Block(Box::new(block))
    }

    /// The value as the content blocks the model sees.
    pub fn into_content(self) -> Content {
        match self {
            ToolValue::Json(value) => vec![json_block(value)],
            ToolValue::Block(block) => vec![block],
            ToolValue::Parts(parts) => parts.into_iter().map(Part::into_block).collect(),
        }
    }

    /// The value as a program calling the tool receives it. Fails if a block cannot be
    /// serialized.
    pub fn to_json(&self) -> serde_json::Result<Value> {
        match self {
            ToolValue::Json(value) => Ok(value.clone()),
            ToolValue::Block(block) => serde_json::to_value(block),
            ToolValue::Parts(parts) => parts.iter().map(Part::to_json).collect(),
        }
    }
}

impl Part {
    /// A string part, shown to the model as text.
    pub fn text(text: impl Into<String>) -> Self {
        Part::Json(Value::String(text.into()))
    }

    /// A content block part, shown to the model as it is.
    pub fn block(block: impl Block) -> Self {
        Part::Block(Box::new(block))
    }

    /// The part as the content block the model sees.
    pub fn into_block(self) -> Box<dyn Block> {
        match self {
            Part::Json(value) => json_block(value),
            Part::Block(block) => block,
        }
    }

    /// The part as a program receives it. Fails if a block cannot be serialized.
    pub fn to_json(&self) -> serde_json::Result<Value> {
        match self {
            Part::Json(value) => Ok(value.clone()),
            Part::Block(block) => serde_json::to_value(block),
        }
    }
}

/// `value` as a block: a string as text, anything else as JSON.
fn json_block(value: Value) -> Box<dyn Block> {
    match value {
        Value::String(text) => Box::new(Text { text }),
        value => Box::new(Json { value }),
    }
}

impl Clone for ToolValue {
    fn clone(&self) -> Self {
        match self {
            ToolValue::Json(value) => ToolValue::Json(value.clone()),
            ToolValue::Block(block) => ToolValue::Block(block.clone_box()),
            ToolValue::Parts(parts) => ToolValue::Parts(parts.clone()),
        }
    }
}

impl Clone for Part {
    fn clone(&self) -> Self {
        match self {
            Part::Json(value) => Part::Json(value.clone()),
            Part::Block(block) => Part::Block(block.clone_box()),
        }
    }
}

impl std::fmt::Display for ToolValue {
    /// The value as text: a string as itself, other JSON compactly, a text block as its text,
    /// any other block as a placeholder naming its type, and a list one part per line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolValue::Json(value) => fmt_json(value, f),
            ToolValue::Block(block) => fmt_block(block.as_ref(), f),
            ToolValue::Parts(parts) => {
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        f.write_str("\n")?;
                    }
                    match part {
                        Part::Json(value) => fmt_json(value, f)?,
                        Part::Block(block) => fmt_block(block.as_ref(), f)?,
                    }
                }
                Ok(())
            }
        }
    }
}

fn fmt_json(value: &Value, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match value {
        Value::String(text) => f.write_str(text),
        value => write!(f, "{value}"),
    }
}

fn fmt_block(block: &dyn Block, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match block.as_any().downcast_ref::<Text>() {
        Some(text) => f.write_str(&text.text),
        None => write!(f, "[{} block]", block_type(block)),
    }
}

impl From<Image> for ToolValue {
    fn from(image: Image) -> Self {
        ToolValue::block(image)
    }
}

impl From<Image> for Part {
    fn from(image: Image) -> Self {
        Part::Block(Box::new(image))
    }
}

/// What a [`Tool`] returns: its JSON Schema, and how it becomes a [`ToolValue`].
///
/// Any `Serialize + JsonSchema` type is an output, becoming [`ToolValue::Json`]; a string is
/// shown to the model as text, and anything else as JSON. An [`Image`] becomes a
/// [`ToolValue::Block`], [`Parts`] [`ToolValue::Parts`], and a [`ToolValue`] itself, for a
/// tool that decides its shape as it runs. A type of your own implements it by hand, for a schema
/// none of these give, and so must not implement both `Serialize` and `JsonSchema`.
pub trait ToolOutput: Send + 'static {
    /// The JSON Schema of the value a program calling the tool receives.
    fn schema() -> Value;
    /// The output as a value. Fails if it cannot be represented.
    fn into_value(self) -> Result<ToolValue, ToolError>;
}

impl<T: Serialize + JsonSchema + Send + 'static> ToolOutput for T {
    fn schema() -> Value {
        output_schema_for::<T>()
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        serde_json::to_value(self)
            .map(ToolValue::Json)
            .map_err(|e| ToolError::message(format!("the result is not JSON: {e}")))
    }
}

impl ToolOutput for Image {
    fn schema() -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "type": {"const": "image"},
                "media_type": {"type": "string"},
                "data": {"type": "string", "contentEncoding": "base64"},
            },
            "required": ["type", "media_type", "data"],
        })
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        Ok(self.into())
    }
}

/// Parts in order, such as text and images together, which become [`ToolValue::Parts`]. Its
/// schema says only that it is an array. A `Vec<Part>` cannot be an output itself, as it would
/// overlap the outputs every `Serialize + JsonSchema` type is.
pub struct Parts(pub Vec<Part>);

impl ToolOutput for Parts {
    fn schema() -> Value {
        serde_json::json!({"type": "array"})
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        Ok(ToolValue::Parts(self.0))
    }
}

/// A value whose shape the tool decides as it runs. Its schema allows any value.
impl ToolOutput for ToolValue {
    fn schema() -> Value {
        serde_json::json!({})
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        Ok(self)
    }
}

/// The JSON Schema (draft 7) of the values `T` deserializes from, whatever their JSON type:
/// subschemas inlined, and without the `$schema`, `title` and top-level `description` keywords,
/// which name and document the Rust type rather than its use. Descriptions come from doc
/// comments, with their line wrapping undone. A tool's input schema is this, and so is that of
/// any other value the model writes, such as a reply parsed as `T`; a tool's output, which the
/// model reads rather than writes, takes [`output_schema_for`].
pub fn input_schema_for<T: JsonSchema>() -> Value {
    generate::<T>(SchemaSettings::draft07())
}

/// The JSON Schema of the value a tool's output `T` serializes to, as [`input_schema_for`] gives
/// the values it deserializes from but following `T`'s serialization, so that fields it skips or
/// renames when serializing are described as they are sent.
pub fn output_schema_for<T: JsonSchema>() -> Value {
    generate::<T>(SchemaSettings::draft07().for_serialize())
}

fn generate<T: JsonSchema>(settings: SchemaSettings) -> Value {
    let settings = settings.with(|s| s.inline_subschemas = true);
    let mut schema = settings.into_generator().into_root_schema_for::<T>().to_value();
    if let Some(fields) = schema.as_object_mut() {
        for keyword in ["$schema", "title", "description"] {
            fields.remove(keyword);
        }
    }
    unwrap_descriptions(&mut schema);
    schema
}

/// Join the lines of every `description` in `schema` that a doc comment wrapped, keeping blank
/// lines between paragraphs and the lines of lists. Keywords whose values are data, such as a
/// `default`, are left as they are; those that hold schemas by name, such as `properties`, are
/// read as schemas whatever the names.
fn unwrap_descriptions(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            for (key, value) in fields.iter_mut() {
                match (key.as_str(), value) {
                    ("description", Value::String(text)) => *text = unwrapped(text),
                    ("default" | "const" | "enum" | "examples", _) => {}
                    ("properties" | "patternProperties" | "$defs" | "definitions", value) => {
                        if let Value::Object(schemas) = value {
                            schemas.values_mut().for_each(unwrap_descriptions);
                        }
                    }
                    (_, value) => unwrap_descriptions(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(unwrap_descriptions),
        _ => {}
    }
}

/// `text` with each line break inside a paragraph replaced by a space, except before a line that
/// starts a list item.
fn unwrapped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        out.push_str(line);
        let Some(next) = lines.peek() else { break };
        let item = next.trim_start();
        let numbered = item.split_once(". ").is_some_and(|(n, _)| n.parse::<u32>().is_ok());
        if line.is_empty()
            || next.is_empty()
            || item.starts_with("- ")
            || item.starts_with("* ")
            || numbered
        {
            out.push('\n');
        } else {
            out.push(' ');
        }
    }
    out
}

/// A tool over JSON values, with schemas given at run time. Agents and [`ToolSet`]s hold tools as
/// `DynTool`s, and every [`Tool`] is one. Implement it directly only for a tool whose schemas are
/// not known until run time, such as one that forwards to a remote server.
#[async_trait]
pub trait DynTool: Send + Sync {
    /// The name the model calls the tool by. Unique within an agent: a [`ToolSet`] refuses two
    /// tools with one name.
    fn name(&self) -> &str;
    /// What the tool does and when to use it, shown to the model.
    fn description(&self) -> &str;
    /// JSON Schema for the tool's input.
    fn schema(&self) -> Value;
    /// JSON Schema for what a successful call returns, as a program calling the tool receives it
    /// (see [`ToolValue::to_json`]). `{}` describes any value, for a tool that cannot say more.
    fn output_schema(&self) -> Value;
    /// Run the tool. A [`ToolError::Failed`] is the error result its caller sees: the model, or
    /// a tool that called it with [`Cx::invoke_tool`].
    async fn call(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError>;
}

#[async_trait]
impl<T: Tool> DynTool for T {
    fn name(&self) -> &str {
        Tool::name(self)
    }
    fn description(&self) -> &str {
        Tool::description(self)
    }
    fn schema(&self) -> Value {
        Tool::schema(self)
    }
    fn output_schema(&self) -> Value {
        T::Output::schema()
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let input = serde_json::from_value(input)
            .map_err(|e| ToolError::message(format!("invalid arguments: {e}")))?;
        Tool::call(self, input, cx).await?.into_value()
    }
}

/// Tools looked up by name: an agent's, or any set passed to
/// [`Cx::invoke_tool`](crate::Cx::invoke_tool).
pub struct ToolSet {
    inner: Vec<Arc<dyn DynTool>>,
    specs: Vec<ToolSpec>,
}

impl ToolSet {
    /// A set holding `tools`. Model APIs take only an object as a tool's input, so a spec's
    /// schema is given `"type": "object"` when its root has no `type` of its own, as an
    /// internally tagged enum's or a remote tool's `anyOf`. Fails with [`Error::InvalidTools`] if
    /// two tools share a name or a tool's input schema has any other `type`; an agent given such
    /// tools fails to spawn with it.
    pub fn new(tools: Vec<Arc<dyn DynTool>>) -> Result<Self> {
        let mut specs: Vec<ToolSpec> = Vec::with_capacity(tools.len());
        for tool in &tools {
            let mut spec = ToolSpec {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                schema: tool.schema(),
            };
            if let Some(fields) = spec.schema.as_object_mut() {
                fields.entry("type").or_insert_with(|| "object".into());
            }
            if specs.iter().any(|seen| seen.name == spec.name) {
                return Err(Error::InvalidTools(format!("two tools are named `{}`", spec.name)));
            }
            if let Some(kind) = spec.schema.get("type").filter(|kind| *kind != "object") {
                return Err(Error::InvalidTools(format!(
                    "tool `{}` takes input of type {kind}, but a tool's input must be a JSON \
                     object (`Empty` for a tool without arguments)",
                    spec.name
                )));
            }
            specs.push(spec);
        }
        Ok(Self { inner: tools, specs })
    }

    /// Every tool's [`ToolSpec`], in the order the tools were given.
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// The tool named `name`.
    pub fn get(&self, name: &str) -> Option<Arc<dyn DynTool>> {
        self.inner.iter().find(|t| t.name() == name).cloned()
    }
}
