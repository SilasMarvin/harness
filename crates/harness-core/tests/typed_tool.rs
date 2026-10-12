//! Typed tools: schemas derived from their types, arguments checked before they run, and results
//! turned into content.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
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

#[async_trait]
impl Tool for SearchTool {
    type Input = Search;
    type Output = Hits;
    fn name(&self) -> &str {
        "search"
    }
    fn description(&self) -> &str {
        "Search."
    }
    async fn call(&self, input: Search, _cx: Cx) -> Result<Hits> {
        self.ran.store(true, Ordering::SeqCst);
        let titles = vec![input.query, input.filter.language];
        Ok(Hits { titles: titles.into_iter().take(input.limit.unwrap_or(2) as usize).collect() })
    }
}

#[test]
fn both_schemas_are_derived_from_the_types() {
    let tool: Arc<dyn DynTool> = Arc::new(SearchTool::default());
    let schema = tool.schema();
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

    let output = tool.output_schema().unwrap();
    assert_eq!(output["properties"]["titles"]["type"], "array");
}

#[tokio::test]
async fn arguments_that_do_not_deserialize_fail_before_the_tool_runs() {
    let harness = Harness::builder().build();
    let tool = SearchTool::default();
    let input = json!({"query": 1, "filter": {"language": "rust"}});
    let error = DynTool::call(&tool, input, Cx::for_test(&harness)).await.unwrap_err();
    assert!(error.to_string().starts_with("tool error: invalid arguments: "), "{error}");
    assert!(!tool.ran.load(Ordering::SeqCst));

    let input = json!({"query": "q", "limit": 1, "filter": {"language": "rust"}});
    let content = DynTool::call(&tool, input, Cx::for_test(&harness)).await.unwrap();
    let json = content[0].as_any().downcast_ref::<Json>().unwrap();
    assert_eq!(json.value, json!({"titles": ["q"]}));
    harness.shutdown().await;
}

#[derive(Deserialize, JsonSchema)]
struct Nothing {}

/// Returns a clone of its value.
struct Returns<O>(O);

#[async_trait]
impl<O: ToolOutput + Clone + Sync> Tool for Returns<O> {
    type Input = Nothing;
    type Output = O;
    fn name(&self) -> &str {
        "returns"
    }
    fn description(&self) -> &str {
        "Return a fixed value."
    }
    async fn call(&self, _input: Nothing, _cx: Cx) -> Result<O> {
        Ok(self.0.clone())
    }
}

async fn content_of<O: ToolOutput + Clone + Sync>(value: O) -> Result<Content> {
    let harness = Harness::builder().build();
    let content = DynTool::call(&Returns(value), json!({}), Cx::for_test(&harness)).await;
    harness.shutdown().await;
    content
}

#[tokio::test]
async fn a_string_becomes_text_and_any_other_value_json() {
    let content = content_of("plain".to_string()).await.unwrap();
    assert_eq!(content[0].as_any().downcast_ref::<Text>().unwrap().text, "plain");
    assert_eq!(DynTool::output_schema(&Returns(String::new())).unwrap()["type"], "string");

    let content = content_of(vec![1, 2]).await.unwrap();
    assert_eq!(content[0].as_any().downcast_ref::<Json>().unwrap().value, json!([1, 2]));

    let image = Image { media_type: "image/png".into(), data: "iVBORw0KGgo=".into() };
    let content = content_of(image).await.unwrap();
    assert_eq!(content[0].as_any().downcast_ref::<Image>().unwrap().media_type, "image/png");
    let schema = DynTool::output_schema(&Returns(Image { media_type: "".into(), data: "".into() }));
    assert_eq!(schema.unwrap()["properties"]["type"]["const"], "image");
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
    let error = content_of(Unserializable).await.unwrap_err();
    assert!(error.to_string().contains("the result is not JSON"), "{error}");
}

/// Searches with a configured maximum for `limit`.
struct Configured(u32);

#[async_trait]
impl Tool for Configured {
    type Input = Search;
    type Output = Hits;
    fn name(&self) -> &str {
        "search"
    }
    fn description(&self) -> &str {
        "Search."
    }
    fn schema(&self) -> Value {
        let mut schema = schema_for::<Search>();
        schema["properties"]["limit"]["maximum"] = self.0.into();
        schema
    }
    async fn call(&self, _input: Search, _cx: Cx) -> Result<Hits> {
        Ok(Hits { titles: Vec::new() })
    }
}

#[test]
fn a_tool_can_refine_its_derived_schema() {
    let tools = ToolSet::new(vec![Arc::new(Configured(5))]);
    assert_eq!(tools.specs()[0].schema["properties"]["limit"]["maximum"], 5);
}
