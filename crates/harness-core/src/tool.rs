use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::content::Block;
use crate::content::Content;
use crate::content::Image;
use crate::content::Json;
use crate::content::Text;
use crate::context::Cx;
use crate::error::Error;
use crate::error::Result;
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
/// ```
/// # use harness_core::{Cx, Result, Tool};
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
/// #[async_trait::async_trait]
/// impl Tool for Adder {
///     type Input = Add;
///     type Output = Sum;
///     fn name(&self) -> &str {
///         "add"
///     }
///     fn description(&self) -> &str {
///         "Add two integers."
///     }
///     async fn call(&self, input: Add, _cx: Cx) -> Result<Sum> {
///         Ok(Sum { sum: input.a + input.b })
///     }
/// }
/// ```
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    /// What the model passes. Arguments that do not deserialize into it fail the call with an
    /// error result reading `invalid arguments: …`, before [`call`](Self::call) runs.
    type Input: DeserializeOwned + JsonSchema + Send + 'static;
    /// What a successful call returns.
    type Output: ToolOutput;

    /// The name the model calls the tool by. Unique within an agent.
    fn name(&self) -> &str;
    /// What the tool does and when to use it, shown to the model.
    fn description(&self) -> &str;
    /// JSON Schema for the input, shown to the model: [`Input`](Self::Input)'s by default.
    /// Override it to add what only this instance knows, such as a configured maximum, without
    /// admitting input that [`Input`](Self::Input) rejects.
    fn schema(&self) -> Value {
        schema_for::<Self::Input>()
    }
    /// Run the tool. An error becomes an error result shown to the model.
    async fn call(&self, input: Self::Input, cx: Cx) -> Result<Self::Output>;
}

/// What a [`Tool`] returns: how it becomes [`Content`], and its JSON Schema, which describes the
/// value a program calling the tool receives (see [`DynTool::output_schema`]).
///
/// Any `Serialize + JsonSchema` type is an output: a value that serializes to a string becomes
/// one [`Text`] block, and any other value one [`Json`] block. An [`Image`] becomes one image
/// block.
pub trait ToolOutput: Send + 'static {
    /// The output's JSON Schema.
    fn schema() -> Value;
    /// The output as content. Fails if it cannot be represented.
    fn into_content(self) -> Result<Content>;
}

impl<T: Serialize + JsonSchema + Send + 'static> ToolOutput for T {
    fn schema() -> Value {
        schema_for::<T>()
    }
    fn into_content(self) -> Result<Content> {
        let block: Box<dyn Block> = match serde_json::to_value(self) {
            Ok(Value::String(text)) => Box::new(Text { text }),
            Ok(value) => Box::new(Json { value }),
            Err(e) => return Err(Error::Tool(format!("the result is not JSON: {e}"))),
        };
        Ok(vec![block])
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
    fn into_content(self) -> Result<Content> {
        Ok(vec![Box::new(self)])
    }
}

/// The JSON Schema (draft 7) of `T`, as tools present it: subschemas inlined, and without the
/// `$schema`, `title` and top-level `description` keywords, which name and document the Rust
/// type rather than the tool. Descriptions come from doc comments, with their line wrapping
/// undone.
pub fn schema_for<T: JsonSchema>() -> Value {
    let settings = SchemaSettings::draft07().with(|s| s.inline_subschemas = true);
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
/// lines between paragraphs.
fn unwrap_descriptions(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            for (key, value) in fields.iter_mut() {
                match value {
                    Value::String(text) if key == "description" => {
                        *text = text
                            .split("\n\n")
                            .map(|p| p.replace('\n', " "))
                            .collect::<Vec<_>>()
                            .join("\n\n");
                    }
                    _ => unwrap_descriptions(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(unwrap_descriptions),
        _ => {}
    }
}

/// A tool over JSON values, with schemas given at run time. Agents and [`ToolSet`]s hold tools as
/// `DynTool`s, and every [`Tool`] is one. Implement it directly only for a tool whose schemas are
/// not known until run time, such as one that forwards to a remote server.
#[async_trait]
pub trait DynTool: Send + Sync {
    /// The name the model calls the tool by. Unique within an agent.
    fn name(&self) -> &str;
    /// What the tool does and when to use it, shown to the model.
    fn description(&self) -> &str;
    /// JSON Schema for the tool's input.
    fn schema(&self) -> Value;
    /// JSON Schema for what a successful call returns, as a program that calls the tool receives
    /// it: one [`Text`] block as a string, one [`Json`] block as its value. `None` promises
    /// nothing about the result.
    fn output_schema(&self) -> Option<Value> {
        None
    }
    /// Run the tool. An error becomes an error result shown to the model.
    async fn call(&self, input: Value, cx: Cx) -> Result<Content>;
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
    fn output_schema(&self) -> Option<Value> {
        Some(T::Output::schema())
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<Content> {
        let input = serde_json::from_value(input)
            .map_err(|e| Error::Tool(format!("invalid arguments: {e}")))?;
        Tool::call(self, input, cx).await?.into_content()
    }
}

/// Tools looked up by name: an agent's, or any set passed to
/// [`Cx::invoke_tool`](crate::Cx::invoke_tool).
pub struct ToolSet {
    inner: Vec<Arc<dyn DynTool>>,
    specs: Vec<ToolSpec>,
}

impl ToolSet {
    /// A set holding `tools`.
    pub fn new(tools: Vec<Arc<dyn DynTool>>) -> Self {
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
    pub fn get(&self, name: &str) -> Option<Arc<dyn DynTool>> {
        self.inner.iter().find(|t| t.name() == name).cloned()
    }
}
