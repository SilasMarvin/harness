use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::content::Block;
use crate::content::Content;
use crate::content::Document;
use crate::content::Image;
use crate::content::Json;
use crate::content::Source;
use crate::content::ToolUse;
use crate::content::render_text;
use crate::cx::Cx;
use crate::depth::MAX_DEPTH;
use crate::depth::drop_deep;
use crate::depth::keep_fitting;
use crate::depth::to_value;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::error::ToolErrorKind;
use crate::foreign::Shared;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::provider::ToolSpec;
use crate::subscription::Event;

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
/// `#[async_trait]`; its future must be `Send`.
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
    fn input_schema(&self) -> Value {
        input_schema_for::<Self::Input>()
    }
    /// Run the tool. A [`ToolError::Failed`] is the error result its caller sees: the model, or
    /// a tool that called it with [`Cx::invoke_tool`].
    fn call(
        &self,
        input: Self::Input,
        cx: Cx,
    ) -> impl Future<Output = Result<Self::Output, ToolError>> + Send;
    /// Whether a call to this tool that has started must finish, as one that writes something no
    /// reader may see half of. Read before each call. The default is false.
    ///
    /// Only a cancel of the agent, or of one it belongs to, and a shutdown of the harness stop such
    /// a call; [`Harness::shutdown_with_grace`](crate::Harness::shutdown_with_grace) gives it time
    /// to finish first. An interrupt, a dropped [`dispatch`](crate::Session::dispatch), a failed
    /// journal write, and the end of the policy, the agent or the call that a sub-agent belongs to
    /// wait for it instead, in the agent and in the sub-agents they stop. So the result of a call
    /// that answers the model is journaled before the interrupt is reported, unless the journal
    /// has failed.
    ///
    /// - A call that waits in tool middleware has not started, and is stopped as any other. One
    ///   that has started keeps the middleware around it until that returns.
    /// - One made with [`Cx::invoke_tool`] keeps the call that made it too, but dropping its future
    ///   ends it. While a stop waits for it, another such call made beside it is `cancelled`.
    /// - While it is [`parked`](Cx::parked) it is stopped as any other.
    /// - The call must end by itself: nothing but a cancel or a shutdown ends one that hangs.
    /// - A process that is killed stops it anywhere. What must hold then too, such as a file that
    ///   is never half written, the tool ensures itself, as by renaming a finished file into place.
    fn must_finish(&self) -> bool {
        false
    }
    /// The result of a call to this tool that a resumed agent's journal left unanswered, read
    /// before the agent runs. `None` answers it with an `unknown outcome` error result, and so does
    /// a [`ToolError::Cancelled`]. It runs while the agent is being resumed, so it must only read
    /// the journal. A tool that records its result with [`Cx::record`] can return it from there.
    /// The default returns `None`.
    fn recover(
        &self,
        call: UnansweredCall,
    ) -> impl Future<Output = Option<Result<Self::Output, ToolError>>> + Send {
        drop(call);
        std::future::ready(None)
    }
}

/// A call that a resumed agent's journal left unanswered, as when the process stopped while it
/// ran, passed to [`Tool::recover`].
pub struct UnansweredCall {
    pub(crate) agent: AgentId,
    pub(crate) tool_use: ToolUse,
    pub(crate) journal: Arc<dyn Journal>,
}

impl UnansweredCall {
    /// The resumed agent.
    pub fn agent(&self) -> AgentId {
        self.agent
    }

    /// The tool use the call answers.
    pub fn tool_use(&self) -> &ToolUse {
        &self.tool_use
    }

    /// The runtime's journal.
    pub fn journal(&self) -> &Arc<dyn Journal> {
        &self.journal
    }

    /// The sub-agents the call spawned, in every run of the agent, in the order of their first
    /// record: every agent whose first record is an `AgentSpawned` that names the resumed agent as
    /// its parent and this tool use as its `tool_use`, and follows the message with the tool use.
    /// One spawned before that message belongs to an earlier call with the same id. Reads every
    /// agent's records.
    pub fn sub_agents(&self) -> BoxStream<'static, Result<AgentId>> {
        let (journal, parent, tool_use) =
            (self.journal.clone(), self.agent, self.tool_use.id.clone());
        Box::pin(async_stream::try_stream! {
            // No checkpoint follows the message of an unanswered call.
            let mut records = journal.load_resume(parent);
            let mut asked = None;
            while let Some(record) = records.next().await {
                let record = record?;
                if let Event::MessageAppended(appended) = &*record.event
                    && appended.message.tool_uses().iter().any(|asks| asks.id == tool_use)
                {
                    asked = Some(record.seq);
                }
            }
            let mut agents = journal.agents();
            while let Some(agent) = agents.next().await {
                let agent = agent?;
                let mut records = journal.load(agent);
                while let Some(record) = records.next().await {
                    let record = record?;
                    if let Event::AgentSpawned(spawned) = &*record.event {
                        if spawned.lineage.parent() == Some(parent)
                            && spawned.tool_use.as_deref() == Some(tool_use.as_str())
                            && asked.is_some_and(|asked| record.seq > asked)
                        {
                            yield agent;
                        }
                        break;
                    }
                }
            }
        })
    }
}

/// The input of a tool that takes no arguments: an empty JSON object. It rejects unknown fields,
/// so a call that passes any argument fails with `invalid arguments: …`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

/// What a tool returns, and what a failed call shows. The model sees it as content blocks, and a
/// program calling the tool receives it as [`to_json`](Self::to_json) gives it, which the tool's
/// [`output_schema`](DynTool::output_schema) describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolValue {
    /// A JSON value. A string becomes a text block holding the string itself; any other value
    /// becomes a JSON block, which providers send to the model as compact JSON text. A program
    /// receives the value unchanged.
    Json(Value),
    /// A content block, such as an [`Image`] or a [`Document`], shown to the model as it is. A
    /// program receives its serialized form, such as `{"type": "image", "media_type", "data"}`.
    Block(Block),
    /// Several parts, shown to the model in order. A program receives them as an array.
    Parts(Vec<Part>),
}

/// One part of a [`ToolValue::Parts`], read as the variant of the same name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// A JSON value, as [`ToolValue::Json`].
    Json(Value),
    /// A content block, as [`ToolValue::Block`].
    Block(Block),
}

impl ToolValue {
    /// A string value, shown to the model as text.
    pub fn text(text: impl Into<String>) -> Self {
        ToolValue::Json(Value::String(text.into()))
    }

    /// The value as the content blocks the model sees.
    pub fn into_content(self) -> Content {
        match self {
            ToolValue::Json(value) => vec![json_block(value)],
            ToolValue::Block(block) => vec![block],
            ToolValue::Parts(parts) => parts.into_iter().map(Part::into_block).collect(),
        }
    }

    /// The value as a program calling the tool receives it.
    pub fn to_json(&self) -> Value {
        match self {
            ToolValue::Json(value) => value.clone(),
            ToolValue::Block(block) => block.to_json(),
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
    pub fn block(block: impl Into<Block>) -> Self {
        Part::Block(block.into())
    }

    /// The part as the content block the model sees.
    pub fn into_block(self) -> Block {
        match self {
            Part::Json(value) => json_block(value),
            Part::Block(block) => block,
        }
    }

    /// The part as a program receives it.
    pub fn to_json(&self) -> Value {
        match self {
            Part::Json(value) => value.clone(),
            Part::Block(block) => block.to_json(),
        }
    }
}

/// `value` as a block: a string as text, anything else as JSON.
fn json_block(value: Value) -> Block {
    match value {
        Value::String(text) => Block::text(text),
        value => Block::Json(Json { value }),
    }
}

impl std::fmt::Display for ToolValue {
    /// The content the model sees, as [`render_text`] shows it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&render_text(&self.clone().into_content()))
    }
}

impl From<Image> for ToolValue {
    fn from(image: Image) -> Self {
        ToolValue::Block(image.into())
    }
}

impl From<Document> for ToolValue {
    fn from(document: Document) -> Self {
        ToolValue::Block(document.into())
    }
}

impl From<Document> for Part {
    fn from(document: Document) -> Self {
        Part::Block(document.into())
    }
}

impl From<Image> for Part {
    fn from(image: Image) -> Self {
        Part::Block(image.into())
    }
}

/// What a [`Tool`] returns: its JSON Schema, and how it becomes a [`ToolValue`].
///
/// Any `Serialize + JsonSchema` type is an output, becoming [`ToolValue::Json`]; a string is
/// shown to the model as text, and anything else as JSON. An [`Image`] or a [`Document`] becomes a
/// [`ToolValue::Block`], and a [`ToolValue`] itself, for a tool that decides its shape as it
/// runs, such as one returning [`ToolValue::Parts`]. A type of your own implements it by hand, for
/// a schema none of these give, and so must not implement both `Serialize` and `JsonSchema`.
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
        match to_value(&self) {
            Ok(value) => Ok(ToolValue::Json(value)),
            Err(e) => {
                drop_deep(self);
                Err(ToolError::message(format!("the result is not JSON: {e}")))
            }
        }
    }
}

impl ToolOutput for Image {
    fn schema() -> Value {
        Source::schema("image", serde_json::json!({}))
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        Ok(self.into())
    }
}

impl ToolOutput for Document {
    fn schema() -> Value {
        Source::schema("attached_document", serde_json::json!({"title": {"type": "string"}}))
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        Ok(self.into())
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
/// subschemas inlined, and without the `$schema`, `title` and top-level `description` keywords.
/// Descriptions come from doc comments, with their line wrapping undone. A field that may be left
/// out, such as an `Option<T>`, is described by its inner type, without `null`, and is not
/// `required`; `T` still accepts it absent or `null`. Use it for a tool's input and any other value
/// the model writes.
pub fn input_schema_for<T: JsonSchema>() -> Value {
    let mut schema = generate::<T>(SchemaSettings::draft07());
    drop_optional_nulls(&mut schema);
    schema
}

/// The JSON Schema of the value a tool's output `T` serializes to, as [`input_schema_for`] gives
/// the values it deserializes from but following `T`'s serialization, so that fields it skips or
/// renames when serializing are described as they are sent.
pub(crate) fn output_schema_for<T: JsonSchema>() -> Value {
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

/// Remove `null` from the schema of every property in `schema` that is not `required`, so that
/// leaving the property out is the only way the schema offers to say "none".
fn drop_optional_nulls(schema: &mut Value) {
    let Value::Object(fields) = schema else {
        if let Value::Array(items) = schema {
            items.iter_mut().for_each(drop_optional_nulls);
        }
        return;
    };
    let required: Vec<String> = match fields.get("required") {
        Some(Value::Array(names)) => {
            names.iter().filter_map(Value::as_str).map(str::to_owned).collect()
        }
        _ => Vec::new(),
    };
    if let Some(Value::Object(properties)) = fields.get_mut("properties") {
        for (name, property) in properties.iter_mut() {
            if !required.contains(name) {
                without_null(property);
            }
        }
    }
    for (key, value) in fields.iter_mut() {
        match (key.as_str(), value) {
            ("default" | "const" | "enum" | "examples", _) => {}
            ("properties" | "patternProperties" | "$defs" | "definitions", value) => {
                if let Value::Object(schemas) = value {
                    schemas.values_mut().for_each(drop_optional_nulls);
                }
            }
            (_, value) => drop_optional_nulls(value),
        }
    }
}

/// `schema` without the `null` that schemars adds for an `Option`: as a `"null"` in `type`, a
/// `null` in `enum`, or an `anyOf` alternative `{"type": "null"}`. A `null` default goes too.
fn without_null(schema: &mut Value) {
    let Value::Object(fields) = schema else { return };
    let null = Value::from("null");
    if let Some(Value::Array(types)) = fields.get_mut("type") {
        if types.len() > 1 {
            types.retain(|t| *t != null);
        }
        if let [only] = types.as_slice() {
            let only = only.clone();
            fields.insert("type".into(), only);
        }
    }
    if let Some(Value::Array(values)) = fields.get_mut("enum")
        && values.len() > 1
    {
        values.retain(|v| !v.is_null());
    }
    if fields.get("default").is_some_and(Value::is_null) {
        fields.remove("default");
    }
    let Some(Value::Array(alternatives)) = fields.get_mut("anyOf") else { return };
    let is_null = |alt: &Value| {
        alt.as_object().is_some_and(|alt| alt.len() == 1 && alt.get("type") == Some(&null))
    };
    if alternatives.len() < 2 || !alternatives.iter().any(is_null) {
        return;
    }
    alternatives.retain(|alt| !is_null(alt));
    if let [Value::Object(_)] = alternatives.as_slice()
        && let Some(Value::Object(mut inner)) = alternatives.pop()
    {
        fields.remove("anyOf");
        inner.append(fields);
        *fields = inner;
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
    /// The tool's name, description and input schema. The name is unique within an agent: a
    /// [`ToolSet`] refuses two tools with one name. It must not change over the tool's lifetime.
    fn spec(&self) -> ToolSpec;
    /// JSON Schema for what a successful call returns, as a program calling the tool receives it
    /// (see [`ToolValue::to_json`]). `{}` describes any value, for a tool that cannot say more.
    /// It must not change over the tool's lifetime.
    fn output_schema(&self) -> Value;
    /// Run the tool. A [`ToolError::Failed`] is the error result its caller sees: the model, or
    /// a tool that called it with [`Cx::invoke_tool`].
    async fn invoke(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError>;
    /// See [`Tool::must_finish`]. The default is false.
    fn must_finish(&self) -> bool {
        false
    }
    /// See [`Tool::recover`]. The default returns `None`.
    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        drop(call);
        None
    }
}

#[async_trait]
impl<T: Tool> DynTool for T {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            input_schema: self.input_schema(),
        }
    }
    fn output_schema(&self) -> Value {
        T::Output::schema()
    }
    async fn invoke(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        let input = serde_json::from_value(input).map_err(|e| {
            ToolError::message(format!("invalid arguments: {e}"))
                .of_kind(ToolErrorKind::InvalidInput)
        })?;
        self.call(input, cx).await?.into_value()
    }
    fn must_finish(&self) -> bool {
        Tool::must_finish(self)
    }
    async fn recover(&self, call: UnansweredCall) -> Option<Result<ToolValue, ToolError>> {
        Tool::recover(self, call).await.map(|r| r.and_then(ToolOutput::into_value))
    }
}

/// Tools looked up by name: an agent's, or any set passed to
/// [`Cx::invoke_tool`](crate::Cx::invoke_tool).
pub struct ToolSet {
    inner: Vec<Shared<dyn DynTool>>,
    specs: Vec<ToolSpec>,
    /// Each tool's position in `inner` and `specs`, by name.
    index: HashMap<String, usize>,
}

impl ToolSet {
    /// A set holding `tools`. A spec's schema is given `"type": "object"` when its root has no
    /// `type`, as an internally tagged enum's has none. Fails with [`Error::InvalidTools`] if two
    /// tools share a name, or a tool's input schema is not a JSON object, such as `true`, has a
    /// `type` other than `"object"`, or nests more than 127 levels deep; an agent given such tools
    /// fails to spawn with it.
    pub fn new(tools: Vec<Arc<dyn DynTool>>) -> Result<Self> {
        Self::of(tools.into_iter().map(Shared::new).collect())
    }

    pub(crate) fn of(tools: Vec<Shared<dyn DynTool>>) -> Result<Self> {
        let mut specs: Vec<ToolSpec> = Vec::with_capacity(tools.len());
        let mut index = HashMap::with_capacity(tools.len());
        for tool in &tools {
            let ToolSpec { name, description, input_schema: mut schema } = tool.spec();
            let what = format!("the input schema of tool `{name}`");
            keep_fitting([&mut schema], MAX_DEPTH, &what)
                .map_err(|e| Error::InvalidTools(e.to_string()))?;
            if index.insert(name.clone(), specs.len()).is_some() {
                return Err(Error::InvalidTools(format!("two tools are named `{name}`")));
            }
            let Some(fields) = schema.as_object_mut() else {
                return Err(Error::InvalidTools(format!(
                    "tool `{name}` has the input schema {schema}, but a tool's input schema must \
                     be a JSON object"
                )));
            };
            let kind = fields.entry("type").or_insert_with(|| "object".into());
            if kind != "object" {
                return Err(Error::InvalidTools(format!(
                    "tool `{name}` takes input of type {kind}, but a tool's input must be a JSON \
                     object (`Empty` for a tool without arguments)"
                )));
            }
            specs.push(ToolSpec { name, description, input_schema: schema });
        }
        Ok(Self { inner: tools, specs, index })
    }

    /// Every tool's [`ToolSpec`], in the order the tools were given.
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// The tool named `name`.
    pub fn get(&self, name: &str) -> Option<Arc<dyn DynTool>> {
        self.index.get(name).map(|&i| Arc::clone(&self.inner[i]))
    }

    /// The [`ToolSpec`] of the tool named `name`, as [`specs`](Self::specs) holds it.
    pub fn spec(&self, name: &str) -> Option<&ToolSpec> {
        self.index.get(name).map(|&i| &self.specs[i])
    }

    /// The tools of this set named in `names`, in this set's order, which need no validation as
    /// a subset of a valid set. Names it has no tool for are ignored.
    pub(crate) fn only(&self, names: &[String]) -> ToolSet {
        let (inner, specs): (Vec<_>, Vec<ToolSpec>) = self
            .inner
            .iter()
            .zip(&self.specs)
            .filter(|(_, spec)| names.contains(&spec.name))
            .map(|(tool, spec)| (tool.clone(), spec.clone()))
            .unzip();
        let index = specs.iter().enumerate().map(|(i, spec)| (spec.name.clone(), i)).collect();
        ToolSet { inner, specs, index }
    }
}
