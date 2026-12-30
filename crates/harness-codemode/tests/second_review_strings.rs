//! Values a program is given or makes that JSON text or a JavaScript number cannot hold.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use harness_codemode::Vm;
use harness_codemode::VmLimits;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use serde_json::Value;
use serde_json::json;

/// Returns an id it was built with, and keeps every input it gets.
struct Ids {
    id: u64,
    inputs: Mutex<Vec<Value>>,
}

#[async_trait]
impl DynTool for Ids {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ids".into(),
            description: "Get an id, or delete one".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "integer", "format": "uint64"}}})
    }

    async fn invoke(&self, input: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.inputs.lock().unwrap().push(input);
        common::json(json!({"id": self.id}))
    }
}

async fn run(source: &str, tools: Vec<Arc<dyn DynTool>>) -> Result<ToolValue, ToolError> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let vm = Arc::new(Vm::new(VmLimits::default()).unwrap());
    let code = common::code_tool(vm, tools).build().unwrap();
    let result = code.invoke(json!({ "source": source }), Cx::for_test(&harness)).await;
    harness.shutdown().await;
    result
}

/// JavaScript cuts strings between UTF-16 units, so cutting text to a length can halve an emoji.
#[tokio::test]
async fn text_cut_inside_an_emoji_is_still_added_to_the_output() {
    let cut = "'ab\u{1F600}cd'.slice(0, 3)";
    let mut failed = Vec::new();
    for source in [
        format!("text({cut});"),
        format!("console.log({cut});"),
        format!("return {cut};"),
        format!("return {{summary: {cut}}};"),
    ] {
        match run(&source, Vec::new()).await {
            Ok(value) => assert!(common::body(&value).contains("ab"), "{source}"),
            Err(e) => failed.push(format!("{source}: {e}")),
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

#[tokio::test]
async fn text_cut_inside_an_emoji_is_still_an_argument() {
    let ids = Arc::new(Ids { id: 1, inputs: Mutex::default() });
    let source = "await tools.ids({text: 'ab\u{1F600}cd'.slice(0, 3)}); return 'done';";
    let result = run(source, vec![ids.clone()]).await;
    assert!(result.is_ok(), "{}", result.unwrap_err());
    assert_eq!(ids.inputs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_id_from_one_call_is_the_same_id_in_the_next() {
    let id = 9_007_199_254_740_993;
    let ids = Arc::new(Ids { id, inputs: Mutex::default() });
    let source = "const {id} = await tools.ids({}); await tools.ids({id});";
    let result = run(source, vec![ids.clone()]).await;
    // Refusing the number loudly would do as well.
    if result.is_ok() {
        assert_eq!(ids.inputs.lock().unwrap()[1], json!({ "id": id }));
    }
}
