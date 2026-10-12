//! A tool built from an async function over Rust types.

use std::future::Future;
use std::marker::PhantomData;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Result;
use harness_core::Tool;
use harness_core::json_content;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::ToolError;

/// A tool from an async function that takes `I` and returns `O`. The model's arguments are
/// deserialized into `I`; arguments that do not deserialize fail with
/// [`ToolError::InvalidArguments`] before the function runs. `O` is returned as one
/// [`Json`](harness_core::Json) block.
///
/// The caller supplies the schemas, written by hand or generated with a schema library. The input
/// schema is what the model sees; the output schema, if given, is the tool's
/// [`output_schema`](Tool::output_schema).
pub struct JsonTool<I, O, F> {
    name: String,
    description: String,
    input_schema: Value,
    output_schema: Option<Value>,
    call: F,
    types: PhantomData<fn(I) -> O>,
}

impl<I, O, F> JsonTool<I, O, F> {
    /// A tool named `name`, described to the model by `description`, whose arguments match
    /// `input_schema`, and which runs `call`.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        call: F,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            output_schema: None,
            call,
            types: PhantomData,
        }
    }

    /// Declare the JSON Schema `O` serializes to.
    pub fn output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }
}

#[async_trait]
impl<I, O, F, Fut> Tool for JsonTool<I, O, F>
where
    I: DeserializeOwned + Send + 'static,
    O: Serialize + Send + 'static,
    F: Fn(I, Cx) -> Fut + Send + Sync,
    Fut: Future<Output = Result<O>> + Send,
{
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema(&self) -> Value {
        self.input_schema.clone()
    }
    fn output_schema(&self) -> Option<Value> {
        self.output_schema.clone()
    }
    async fn call(&self, input: Value, cx: Cx) -> Result<Content> {
        let input = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        let output = (self.call)(input, cx).await?;
        json_content(output).map_err(|e| {
            ToolError::Execution { message: format!("the result is not JSON: {e}") }.into()
        })
    }
}

#[cfg(test)]
mod tests {
    use harness_core::Harness;
    use harness_core::Json;
    use serde::Deserialize;
    use serde_json::json;

    use super::*;

    #[derive(Deserialize)]
    struct Add {
        a: i64,
        b: i64,
    }

    #[derive(Serialize)]
    struct Sum {
        sum: i64,
    }

    fn add() -> impl Tool {
        JsonTool::new(
            "add",
            "Add two integers.",
            json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}}}),
            |input: Add, _cx: Cx| async move { Ok(Sum { sum: input.a + input.b }) },
        )
        .output_schema(json!({"type":"object","properties":{"sum":{"type":"integer"}}}))
    }

    #[tokio::test]
    async fn arguments_become_the_input_type_and_the_output_one_json_block() {
        let harness = Harness::builder().build();
        let tool = add();
        let content = tool.call(json!({"a": 2, "b": 3}), Cx::for_test(&harness)).await.unwrap();
        let [block] = content.as_slice() else { panic!("one block") };
        assert_eq!(block.as_any().downcast_ref::<Json>().unwrap().value, json!({"sum": 5}));
        assert!(tool.output_schema().is_some());
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn arguments_that_do_not_fit_the_input_type_are_invalid() {
        let harness = Harness::builder().build();
        let error = add().call(json!({"a": "two"}), Cx::for_test(&harness)).await.unwrap_err();
        assert!(error.to_string().contains("invalid"), "{error}");
        harness.shutdown().await;
    }
}
