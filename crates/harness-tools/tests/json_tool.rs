//! `JsonTool` in an agent, behind `SchemaValidation`.

use std::sync::Arc;

use harness_core::Agent;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::ToolResult;
use harness_core::text_of;
use harness_middleware::SchemaValidation;
use harness_policies::Chat;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_tools::JsonTool;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

#[derive(Deserialize)]
struct Input {
    n: i64,
}

#[tokio::test]
async fn a_result_that_breaks_the_declared_output_schema_is_reported_as_the_tools_fault() {
    // Declares an integer `n` but returns it as a string.
    let tool = JsonTool::new(
        "count",
        "Count.",
        json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]}),
        |input: Input, _cx: Cx| async move { Ok(json!({"n": input.n.to_string()})) },
    )
    .output_schema(json!({"type":"object","properties":{"n":{"type":"integer"}}}));
    let provider = ScriptedProvider::new([
        Step::tool_calls(vec![("c1", "count", json!({"n": 3}))]),
        Step::text("done"),
    ]);
    let agent = Agent::new(provider.clone(), Arc::new(Chat))
        .tool(Arc::new(tool))
        .layer_tool(Arc::new(SchemaValidation::new()));
    let harness = Harness::builder().build();
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;

    let requests = provider.requests();
    let result = requests[1].messages.last().unwrap().content[0]
        .as_any()
        .downcast_ref::<ToolResult>()
        .unwrap();
    let text = text_of(&result.content);
    assert!(result.is_error && text.contains("bug in the tool") && text.contains("/n"), "{text}");
}

#[tokio::test]
async fn a_result_that_is_not_json_fails_the_call() {
    let tool = JsonTool::new(
        "pairs",
        "Return a map keyed by pairs.",
        json!({"type":"object"}),
        |_input: Value, _cx: Cx| async move { Ok(std::collections::HashMap::from([((1, 2), "pair")])) },
    );
    let harness = Harness::builder().build();
    let error =
        harness_core::Tool::call(&tool, json!({}), Cx::for_test(&harness)).await.unwrap_err();
    assert!(error.to_string().contains("not JSON"), "{error}");
    harness.shutdown().await;
}
