use std::sync::Arc;

use anyhow::Result;
use harness_codemode::CodeTool;
use harness_codemode::Vm;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::Tool;
use harness_core::ToolResult;
use harness_middleware::OutputValidator;
use harness_middleware::SchemaValidation;
use harness_middleware::ValidateOutput;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_tools::JsonTool;
use serde_json::json;

struct Check;
#[async_trait::async_trait]
impl OutputValidator for Check {
    async fn validate(
        &self,
        _: &harness_core::ToolInvoke,
        _: &harness_core::Content,
    ) -> std::result::Result<(), String> {
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let vm = Arc::new(Vm::from_bytes(&std::fs::read(std::env::var("HARNESS_CODE_GUEST")?)?)?);
    let numbers: Arc<dyn Tool> = Arc::new(
        JsonTool::new(
            "lookup",
            "Double a fixture number",
            json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
            |input: serde_json::Value, _cx| async move {
                Ok(json!({"value":input["value"].as_i64().unwrap() * 2}))
            },
        )
        .with_output_schema(
            json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
        ),
    );
    let strings: Arc<dyn Tool> = Arc::new(
        JsonTool::new(
            "lookup",
            "Uppercase fixture text",
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
            |input: serde_json::Value, _cx| async move {
                Ok(json!({"value":input["value"].as_str().unwrap().to_uppercase()}))
            },
        )
        .with_output_schema(
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        ),
    );
    let number_code = Arc::new(CodeTool::new(vm.clone(), &[numbers])?.with_name("number_code")?);
    let text_code = Arc::new(CodeTool::new(vm, &[strings])?.with_name("text_code")?);

    let provider = ScriptedProvider::new([
        Step::tool_calls([
            (
                "numbers",
                "number_code",
                json!({"source":"return (await Promise.all([tools.lookup({value:2}),tools.lookup({value:3})])).map(r=>r.value);"}),
            ),
            (
                "strings",
                "text_code",
                json!({"source":"return (await tools.lookup({value:'hello'})).value;"}),
            ),
            ("ordinary", "echo", json!({"text":"normal tool"})),
        ]),
        Step::text("All fixture tool work settled."),
    ]);
    let journal = MemoryJournal::new();
    let harness = Harness::builder()
        .journal(journal.clone())
        .layer_tool(Arc::new(SchemaValidation::new()))
        .layer_tool(Arc::new(ValidateOutput::new(Arc::new(Check))))
        .build();
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat))
        .tool(number_code)
        .tool(text_code)
        .tool(Arc::new(EchoTool));
    let mut handle =
        harness.spawn(agent).prompt("Run harmless composition fixtures").execute().await?;
    let outcome = handle.join().await;
    harness.shutdown().await;
    outcome?;
    let advertised =
        provider.requests()[0].tools.iter().map(|spec| spec.name.clone()).collect::<Vec<_>>();
    let results = harness_core::project(journal.records()).iter().flat_map(|message| &message.content)
        .filter_map(|block| block.as_any().downcast_ref::<ToolResult>())
        .map(|result| Ok(json!({"id":result.id,"error":result.is_error,"value":harness_core::programmatic_value(&result.content)?})))
        .collect::<harness_core::Result<Vec<_>>>()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({"advertised":advertised,"results":results}))?
    );
    Ok(())
}
