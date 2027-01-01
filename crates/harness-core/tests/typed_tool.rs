//! Typed tools: schemas derived from their types, arguments checked before they run, and results
//! turned into content.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::NoopJournal;
use harness_core::*;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

/// A search, which documents the type, not the tool.
#[derive(Deserialize, JsonSchema)]
struct Search {
    /// What to
    /// look for.
    query: String,
    /// At most this many results.
    limit: Option<u32>,
    filter: Filter,
}

#[derive(Deserialize, JsonSchema)]
struct Filter {
    /// A note for Rust readers.
    #[schemars(description = "The language to search in.")]
    language: String,
}

#[derive(Serialize, JsonSchema)]
struct Hits {
    titles: Vec<String>,
}

/// Returns the query and language as titles, and records that it ran.
#[derive(Default)]
struct SearchTool {
    ran: AtomicBool,
}

impl Tool for SearchTool {
    type Input = Search;
    type Output = Hits;
    fn name(&self) -> &str {
        "search"
    }
    fn description(&self) -> &str {
        "Search."
    }
    async fn call(&self, input: Search, _cx: Cx) -> Result<Hits, ToolError> {
        self.ran.store(true, Ordering::SeqCst);
        let titles = vec![input.query, input.filter.language];
        Ok(Hits { titles: titles.into_iter().take(input.limit.unwrap_or(2) as usize).collect() })
    }
}

#[test]
fn both_schemas_are_derived_from_the_types() {
    let tool: Arc<dyn DynTool> = Arc::new(SearchTool::default());
    let schema = tool.spec().input_schema;
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["query"]["description"], "What to look for.");
    assert!(schema.get("description").is_none());
    let language = &schema["properties"]["filter"]["properties"]["language"];
    assert_eq!(language["type"], "string");
    assert_eq!(language["description"], "The language to search in.");
    let mut required: Vec<&str> =
        schema["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    required.sort();
    assert_eq!(required, ["filter", "query"]);
    let text = schema.to_string();
    assert!(!text.contains("$ref") && !text.contains("$schema") && !text.contains("\"title\""));

    assert_eq!(tool.output_schema()["properties"]["titles"]["type"], "array");
}

#[derive(Deserialize, JsonSchema)]
struct Optional {
    count: Option<u32>,
    /// The filter to apply.
    filter: Option<Filter>,
    mode: Option<Mode>,
    #[serde(default)]
    tags: Option<Vec<Option<String>>>,
    #[schemars(required)]
    named: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Fast,
    Slow,
}

#[test]
fn an_optional_field_is_its_inner_type_and_not_required() {
    let schema = input_schema_for::<Optional>();
    let properties = &schema["properties"];
    assert_eq!(properties["count"]["type"], "integer");
    let filter = &properties["filter"];
    assert_eq!(filter["type"], "object");
    assert_eq!(filter["description"], "The filter to apply.");
    assert_eq!(filter["properties"]["language"]["type"], "string");
    assert!(filter.get("anyOf").is_none(), "{filter}");
    assert_eq!(properties["mode"], json!({"type": "string", "enum": ["fast", "slow"]}));
    assert_eq!(properties["tags"], json!({"type": "array", "items": {"type": ["string", "null"]}}));
    assert_eq!(schema["required"], json!(["named"]));

    let absent: Optional = serde_json::from_value(json!({"named": null})).unwrap();
    assert!(absent.count.is_none() && absent.filter.is_none() && absent.tags.is_none());
    let null = json!({"count": null, "filter": null, "mode": null, "tags": null, "named": "n"});
    let null: Optional = serde_json::from_value(null).unwrap();
    assert!(null.count.is_none() && null.mode.is_none() && null.named.is_some());
}

#[tokio::test]
async fn arguments_that_do_not_deserialize_fail_before_the_tool_runs() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let tool = SearchTool::default();
    let input = json!({"query": 1, "filter": {"language": "rust"}});
    let error = tool.invoke(input, Cx::for_test(&harness)).await.unwrap_err();
    assert!(matches!(&error, ToolError::Failed { .. }), "{error:?}");
    assert!(error.to_string().starts_with("invalid arguments: "), "{error}");
    assert!(!tool.ran.load(Ordering::SeqCst));

    let input = json!({"query": "q", "limit": 1, "filter": {"language": "rust"}});
    let value = tool.invoke(input, Cx::for_test(&harness)).await.unwrap();
    assert_eq!(value.to_json(), json!({"titles": ["q"]}));
    harness.shutdown().await;
}

/// Takes and returns types that wrap others.
struct WrappingTool;

#[derive(Deserialize, JsonSchema)]
struct WrappedSearch(Search);

#[derive(Serialize, JsonSchema)]
struct WrappedHits(Hits);

impl Tool for WrappingTool {
    type Input = WrappedSearch;
    type Output = WrappedHits;
    fn name(&self) -> &str {
        "wrapping"
    }
    fn description(&self) -> &str {
        "Search."
    }
    async fn call(&self, input: WrappedSearch, _cx: Cx) -> Result<WrappedHits, ToolError> {
        Ok(WrappedHits(Hits { titles: vec![input.0.query] }))
    }
}

#[tokio::test]
async fn an_input_and_an_output_that_wrap_other_types_read_as_those() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let input = json!({"query": "q", "filter": {"language": "rust"}});
    let value = WrappingTool.invoke(input, Cx::for_test(&harness)).await.unwrap();
    assert_eq!(value.to_json(), json!({"titles": ["q"]}));
}

#[derive(Deserialize, JsonSchema)]
struct Nothing {}

/// Returns a clone of its value.
struct Fixed<O>(O);

impl<O: ToolOutput + Clone + Sync> Tool for Fixed<O> {
    type Input = Nothing;
    type Output = O;
    fn name(&self) -> &str {
        "returns"
    }
    fn description(&self) -> &str {
        "Return a fixed value."
    }
    async fn call(&self, _input: Nothing, _cx: Cx) -> Result<O, ToolError> {
        Ok(self.0.clone())
    }
}

async fn value_of<O: ToolOutput + Clone + Sync>(output: O) -> Result<ToolValue, ToolError> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let value = Fixed(output).invoke(json!({}), Cx::for_test(&harness)).await;
    harness.shutdown().await;
    value
}

#[tokio::test]
async fn outputs_become_values_and_values_content() {
    let value = value_of("plain".to_string()).await.unwrap();
    assert!(matches!(&value, ToolValue::Json(Value::String(text)) if text == "plain"));
    assert_eq!(Fixed(String::new()).output_schema(), json!({"type": "string"}));
    let content = value.into_content();
    assert_eq!(content[0].as_text().unwrap().text, "plain");

    let value = value_of(42).await.unwrap();
    assert!(matches!(&value, ToolValue::Json(number) if number == &json!(42)));
    assert_eq!(value.into_content()[0].as_json().unwrap().value, json!(42));

    let image =
        Image::new(Source::Inline { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() });
    let value = value_of(image.clone()).await.unwrap();
    let ToolValue::Block(block) = &value else { panic!("an image is a block") };
    assert_eq!(block.as_image(), Some(&image));
    assert_eq!(
        value.to_json(),
        json!({"type": "image", "media_type": "image/png", "data": "iVBORw0KGgo="})
    );
    assert_eq!(Fixed(image.clone()).output_schema(), <Image as ToolOutput>::schema());

    let list = ToolValue::Parts(vec![Part::text("a"), Part::Json(json!({"b": 1})), image.into()]);
    assert_eq!(list.to_json()[1], json!({"b": 1}));
    let content = list.into_content();
    assert_eq!(content.len(), 3);
    assert!(content[0].as_text().is_some() && matches!(content[1], Block::Json(_)));
    assert!(matches!(content[2], Block::Image(_)));
}

/// Fails to serialize.
#[derive(Clone, JsonSchema)]
struct Unserializable;

impl Serialize for Unserializable {
    fn serialize<S: serde::Serializer>(&self, _: S) -> std::result::Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("no"))
    }
}

#[tokio::test]
async fn a_result_that_does_not_serialize_fails_the_call() {
    let error = value_of(Unserializable).await.unwrap_err();
    assert!(error.to_string().contains("the result is not JSON"), "{error}");
}

/// Searches with a configured maximum for `limit`.
struct Configured(u32);

impl Tool for Configured {
    type Input = Search;
    type Output = Hits;
    fn name(&self) -> &str {
        "search"
    }
    fn description(&self) -> &str {
        "Search."
    }
    fn input_schema(&self) -> Value {
        let mut schema = input_schema_for::<Search>();
        schema["properties"]["limit"]["maximum"] = self.0.into();
        schema
    }
    async fn call(&self, _input: Search, _cx: Cx) -> Result<Hits, ToolError> {
        Ok(Hits { titles: Vec::new() })
    }
}

#[test]
fn a_tool_can_refine_its_derived_schema() {
    let tools = ToolSet::new(vec![Arc::new(Configured(5))]).unwrap();
    assert_eq!(tools.specs()[0].input_schema["properties"]["limit"]["maximum"], 5);
}

/// Fails with text and an image.
struct Shows;

impl Tool for Shows {
    type Input = Nothing;
    type Output = String;
    fn name(&self) -> &str {
        "shows"
    }
    fn description(&self) -> &str {
        "Fail, showing what went wrong."
    }
    async fn call(&self, _input: Nothing, _cx: Cx) -> Result<String, ToolError> {
        let image = Image::new(Source::Inline {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        });
        Err(ToolError::failed(ToolValue::Parts(vec![Part::text("it broke"), image.into()])))
    }
}

#[tokio::test]
async fn a_failed_call_shows_the_model_its_content() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(harness_testing::ScriptedProvider::new([
        harness_testing::Step::tool_use("c1", "shows", json!({})),
        harness_testing::Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(common::ToolLoop)).tool(Arc::new(Shows));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;
    let request = &provider.requests()[1];
    let result =
        request.messages.iter().flat_map(|m| &m.content).find_map(Block::as_tool_result).unwrap();
    assert!(result.is_error);
    assert_eq!(result.content[0].as_text().unwrap().text, "it broke");
    assert!(matches!(result.content[1], Block::Image(_)));
}

/// Serializes differently from how it deserializes.
#[derive(Serialize, Deserialize, JsonSchema)]
struct Asymmetric {
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    hits: Vec<u32>,
    #[serde(rename(serialize = "out", deserialize = "in"))]
    renamed: u32,
}

#[test]
fn an_output_schema_describes_what_the_output_serializes_to() {
    let schema = <Asymmetric as ToolOutput>::schema();
    let value = serde_json::to_value(Asymmetric { hits: Vec::new(), renamed: 1 }).unwrap();
    assert_eq!(value, json!({"out": 1}));
    let required: Vec<&str> =
        schema["required"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(required, ["out"]);
    assert!(schema["properties"].get("in").is_none());
    let input = input_schema_for::<Asymmetric>();
    assert!(input["properties"].get("in").is_some());
}

/// An internally tagged input, whose schema has no `type` of its own.
#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind")]
#[allow(dead_code)]
enum Choice {
    One { a: u32 },
    Two { b: String },
}

#[test]
fn a_spec_gives_an_input_schema_without_a_type_the_object_type() {
    let schema = input_schema_for::<Choice>();
    assert!(schema.get("type").is_none() && schema.get("oneOf").is_some());
    let tools = ToolSet::new(vec![Arc::new(Remote(schema.clone()))]).unwrap();
    let spec = &tools.specs()[0].input_schema;
    assert_eq!(spec["type"], "object");
    assert_eq!(spec["oneOf"], schema["oneOf"]);
}

/// Documented with a list and a multi-line default.
#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Documented {
    /// A property
    /// named default.
    default: u32,
    /// Pick one:
    /// - first
    /// - second
    ///
    /// Wrapped
    /// paragraph.
    #[serde(default = "two_lines")]
    choice: String,
}

fn two_lines() -> String {
    "a\nb".into()
}

#[test]
fn descriptions_are_unwrapped_but_lists_and_data_are_kept() {
    let schema = input_schema_for::<Documented>();
    let choice = &schema["properties"]["choice"];
    assert_eq!(choice["description"], "Pick one:\n- first\n- second\n\nWrapped paragraph.");
    assert_eq!(choice["default"], "a\nb");
    assert_eq!(schema["properties"]["default"]["description"], "A property named default.");
}

#[test]
fn runtime_errors_stop_a_call_only_when_it_was_cancelled_or_shut_down() {
    assert!(matches!(
        ToolError::from(Error::Cancelled),
        ToolError::Cancelled(CancelCause::Cancelled)
    ));
    assert!(matches!(
        ToolError::from(Error::ShutDown),
        ToolError::Cancelled(CancelCause::ShutDown)
    ));
    let journal = ToolError::from(Error::Journal("disk full".into()));
    assert!(matches!(&journal, ToolError::Failed { .. }), "{journal:?}");
    assert!(journal.to_string().contains("disk full"));
}

#[test]
fn a_block_is_shown_as_itself_and_given_to_programs_serialized() {
    let value = ToolValue::Block(Block::text("hi"));
    assert_eq!(value.to_json(), json!({"type": "text", "text": "hi"}));
    assert_eq!(value.to_string(), "hi");
    let json = ToolValue::Block(Block::Json(Json { value: json!({"a": 1}) }));
    assert_eq!(json.to_string(), ToolValue::Json(json!({"a": 1})).to_string());
    let png =
        Image::new(Source::Inline { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() });
    let image = ToolValue::from(png.clone());
    assert_eq!(
        image.to_json(),
        json!({"type": "image", "media_type": "image/png", "data": "iVBORw0KGgo="})
    );
    assert_eq!(image.to_string(), "");
    assert!(matches!(image.into_content()[0], Block::Image(_)));
    let parts = ToolValue::Parts(vec![Part::text("a"), png.into(), Part::text("b")]);
    assert_eq!(parts.to_string(), "a\nb");
}

#[tokio::test]
async fn a_tool_can_return_parts_or_decide_its_shape_as_it_runs() {
    let parts =
        ToolValue::Parts(vec![Part::text("caption"), Part::block(Text { text: "raw".into() })]);
    let value = value_of(parts).await.unwrap();
    assert_eq!(value.to_json(), json!(["caption", {"type": "text", "text": "raw"}]));
    assert_eq!(value.into_content().len(), 2);

    let decided = value_of(ToolValue::text("either")).await.unwrap();
    assert_eq!(decided.to_json(), json!("either"));
    assert_eq!(<ToolValue as ToolOutput>::schema(), json!({}));
}

/// Takes `()`, whose schema is `{"type": "null"}`.
struct TakesUnit;

impl Tool for TakesUnit {
    type Input = ();
    type Output = String;
    fn name(&self) -> &str {
        "unit"
    }
    fn description(&self) -> &str {
        "Take nothing, wrongly."
    }
    async fn call(&self, _input: (), _cx: Cx) -> Result<String, ToolError> {
        Ok(String::new())
    }
}

/// A tool whose input schema is given at run time.
struct Remote(Value);

#[async_trait]
impl DynTool for Remote {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "remote".into(),
            description: "Forward to a remote server.".into(),
            input_schema: self.0.clone(),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> Result<ToolValue, ToolError> {
        Ok(ToolValue::text(""))
    }
}

#[test]
fn a_tool_set_rejects_shared_names_and_inputs_that_are_not_objects() {
    let error =
        ToolSet::new(vec![Arc::new(SearchTool::default()), Arc::new(Configured(5))]).err().unwrap();
    assert!(matches!(&error, Error::InvalidTools(why) if why == "two tools are named `search`"));

    let error = ToolSet::new(vec![Arc::new(TakesUnit)]).err().unwrap();
    assert!(error.to_string().contains("tool `unit` takes input of type \"null\""), "{error}");
    let error = ToolSet::new(vec![Arc::new(Remote(json!({"type": "string"})))]).err().unwrap();
    assert!(error.to_string().contains("must be a JSON object"), "{error}");
    for boolean in [true, false] {
        let error = ToolSet::new(vec![Arc::new(Remote(json!(boolean)))]).err().unwrap();
        assert!(matches!(&error, Error::InvalidTools(_)), "{error}");
        assert!(error.to_string().contains("input schema must be a JSON object"), "{error}");
    }

    let untyped = json!({"anyOf": [{"type": "object"}, {"type": "object"}]});
    let tools = ToolSet::new(vec![Arc::new(Remote(untyped.clone()))]).unwrap();
    let mut typed = untyped.clone();
    typed["type"] = "object".into();
    assert_eq!(tools.specs()[0].input_schema, typed);
    assert_eq!(tools.get("remote").unwrap().spec().input_schema, untyped);
}

#[tokio::test]
async fn an_agent_whose_tools_share_a_name_does_not_spawn() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let provider = Arc::new(harness_testing::ScriptedProvider::new([]));
    let agent = Agent::new(provider.clone(), Arc::new(common::ToolLoop))
        .tool(Arc::new(SearchTool::default()))
        .tool(Arc::new(Configured(5)));
    let error = harness.spawn(agent).prompt("go").execute().await.err().unwrap();
    assert!(matches!(&error, Error::InvalidTools(why) if why.contains("`search`")), "{error}");
    assert!(provider.requests().is_empty());
    harness.shutdown().await;
}

/// Takes no arguments.
struct Clock;

impl Tool for Clock {
    type Input = Empty;
    type Output = u64;
    fn name(&self) -> &str {
        "now"
    }
    fn description(&self) -> &str {
        "The time."
    }
    async fn call(&self, _input: Empty, _cx: Cx) -> Result<u64, ToolError> {
        Ok(0)
    }
}

#[tokio::test]
async fn an_empty_input_is_an_object_without_fields() {
    assert_eq!(
        input_schema_for::<Empty>(),
        json!({"type": "object", "additionalProperties": false})
    );
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let value = Clock.invoke(json!({}), Cx::for_test(&harness)).await.unwrap();
    assert_eq!(value.to_json(), json!(0));
    let error = Clock.invoke(json!({"zone": "utc"}), Cx::for_test(&harness)).await;
    assert!(error.unwrap_err().to_string().starts_with("invalid arguments: unknown field"));
    harness.shutdown().await;
}

#[test]
fn any_error_becomes_a_failure_showing_its_message() {
    let error = "rust".parse::<u32>().map_err(ToolError::message).unwrap_err();
    let ToolError::Failed { value, .. } = &error else { panic!("{error:?}") };
    assert!(matches!(**value, ToolValue::Json(Value::String(_))), "{error:?}");
    assert_eq!(error.to_string(), "invalid digit found in string");
}
