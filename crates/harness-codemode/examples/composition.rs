//! A code tool over two typed tools, driven by a scripted provider so it needs no credentials.
//! The model's program calls both tools at once and combines their results; the example prints
//! what the model was told and what it got back.

use std::sync::Arc;

use anyhow::Result;
use harness_codemode::CodeTool;
use harness_codemode::Vm;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::Json;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolResult;
use harness_middleware::SchemaValidation;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_tools::JsonTool;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;

#[derive(Deserialize)]
struct Number {
    value: i64,
}

#[derive(Deserialize, Serialize)]
struct Words {
    value: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let double: Arc<dyn Tool> = Arc::new(
        JsonTool::new(
            "double",
            "Double a number.",
            json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
            |input: Number, _cx| async move {
                let value = input.value.checked_mul(2).ok_or_else(|| {
                    harness_core::Error::Tool("the double does not fit in 64 bits".into())
                })?;
                Ok(json!({"value": value}))
            },
        )
        .output_schema(
            json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
        ),
    );
    let shout: Arc<dyn Tool> = Arc::new(
        JsonTool::new(
            "shout",
            "Uppercase some text.",
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
            |input: Words, _cx| async move { Ok(Words { value: input.value.to_uppercase() }) },
        )
        .output_schema(
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}),
        ),
    );
    let code = CodeTool::new(Arc::new(Vm::new()?), vec![double, shout])?;

    let provider = ScriptedProvider::new([
        Step::tool_call(
            "combined",
            "code",
            json!({"source": r#"
                const [number, words] = await Promise.all([
                    tools.double({value: 21}),
                    tools.shout({value: 'hello'}),
                ]);
                return {number: number.value, words: words.value};
            "#}),
        ),
        Step::text("Done."),
    ]);
    let harness = Harness::builder().layer_tool(Arc::new(SchemaValidation::new())).build();
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat)).tool(Arc::new(code));
    let mut handle = harness.spawn(agent).prompt("Combine the tools.").execute().await?;
    let outcome = handle.join().await;
    harness.shutdown().await;
    outcome?;

    let requests = provider.requests();
    println!("The model was told:\n{}\n", requests[0].tools[0].description);
    let result = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| block.as_any().downcast_ref::<ToolResult>())
        .expect("the program's result");
    for block in &result.content {
        if let Some(json) = block.as_any().downcast_ref::<Json>() {
            println!("The program returned: {}", json.value);
        } else if let Some(text) = block.as_any().downcast_ref::<Text>() {
            println!("The program wrote: {}", text.text);
        }
    }
    Ok(())
}
