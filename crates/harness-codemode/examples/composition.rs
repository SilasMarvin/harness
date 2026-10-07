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
            "double",
            "Double a fixture number",
            json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
            |input: serde_json::Value, _cx| async move {
                let value = input["value"]
                    .as_i64()
                    .and_then(|value| value.checked_mul(2))
                    .ok_or_else(|| {
                        harness_core::Error::Tool(
                            "value must be an integer whose double fits in i64".into(),
                        )
                    })?;
                Ok(json!({"value":value}))
            },
        )
        .with_output_schema(
            json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
        ),
    );
    let strings: Arc<dyn Tool> = Arc::new(
        JsonTool::new(
            "uppercase",
            "Uppercase fixture text",
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
            |input: serde_json::Value, _cx| async move {
                let value = input["value"]
                    .as_str()
                    .ok_or_else(|| harness_core::Error::Tool("value must be a string".into()))?;
                Ok(json!({"value":value.to_uppercase()}))
            },
        )
        .with_output_schema(
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        ),
    );
    let tools: Vec<Arc<dyn Tool>> = vec![numbers, strings];
    let code = Arc::new(CodeTool::new(vm, tools)?);

    let provider = ScriptedProvider::new([
        Step::tool_calls([
            (
                "combined",
                "code",
                json!({"source": r#"
                    const [number, upper] = await Promise.all([
                        tools.double({value: 3}),
                        tools.uppercase({value: 'hello'}),
                    ]);
                    return {number: number.value, text: upper.value};
                "#}),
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
        .tool(code)
        .tool(Arc::new(EchoTool));
    let mut handle =
        harness.spawn(agent).prompt("Run harmless composition fixtures").execute().await?;
    let outcome = handle.join().await;
    harness.shutdown().await;
    outcome?;
    let advertised = provider.requests()[0]
        .tools
        .iter()
        .map(|spec| json!({"name":spec.name,"description":spec.description}))
        .collect::<Vec<_>>();
    let messages = harness_core::project(journal.records());
    let results = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| block.as_any().downcast_ref::<ToolResult>())
        .map(|result| {
            Ok(json!({
                "id": result.id,
                "error": result.is_error,
                "value": harness_core::programmatic_value(&result.content)?,
            }))
        })
        .collect::<harness_core::Result<Vec<_>>>()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({"advertised":advertised,"results":results}))?
    );
    Ok(())
}
