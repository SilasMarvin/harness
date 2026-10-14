//! A code tool over two typed tools, driven by a scripted provider so it needs no credentials.
//! The model's program calls both tools at once and combines their results; the example prints
//! what the model was told and what it got back.

use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::Result;
use harness_codemode::CodeTool;
use harness_codemode::Limits;
use harness_codemode::Vm;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::Json;
use harness_core::NoopJournal;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_middleware::SchemaValidation;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;

#[derive(Deserialize, Serialize, JsonSchema)]
struct Number {
    value: i64,
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct Words {
    value: String,
}

struct Double;

impl Tool for Double {
    type Input = Number;
    type Output = Number;
    fn name(&self) -> &str {
        "double"
    }
    fn description(&self) -> &str {
        "Double a number."
    }
    async fn call(&self, input: Number, _cx: Cx) -> Result<Number, ToolError> {
        let value = input
            .value
            .checked_mul(2)
            .ok_or_else(|| ToolError::message("the double does not fit in 64 bits"))?;
        Ok(Number { value })
    }
}

struct Shout;

impl Tool for Shout {
    type Input = Words;
    type Output = Words;
    fn name(&self) -> &str {
        "shout"
    }
    fn description(&self) -> &str {
        "Uppercase some text."
    }
    async fn call(&self, input: Words, _cx: Cx) -> Result<Words, ToolError> {
        Ok(Words { value: input.value.to_uppercase() })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let code = CodeTool::builder(Arc::new(Vm::new(Limits::default())?))
        .tool(Arc::new(Double))
        .tool(Arc::new(Shout))
        .build()?;

    let provider = Arc::new(ScriptedProvider::new([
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
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal))
        .layer_tool(Arc::new(SchemaValidation::new()))
        .build();
    let turns = harness_policies::Turns {
        on_max_tokens: harness_policies::OnMaxTokens::Fail,
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let agent = Agent::new(provider.clone(), Arc::new(harness_policies::Chat::new(turns)))
        .tool(Arc::new(code));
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
