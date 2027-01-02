use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::Context;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::Tool;
use harness_core::ToolError;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Add {
    a: i64,
    b: i64,
}

struct Adder;

impl Tool for Adder {
    type Input = Add;
    type Output = i64;

    fn name(&self) -> &str {
        "add"
    }

    fn description(&self) -> &str {
        "Add two integers."
    }

    async fn call(&self, input: Add, _cx: Cx) -> Result<i64, ToolError> {
        input.a.checked_add(input.b).ok_or_else(|| ToolError::message("the sum overflows"))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider = AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?;
    let chat = Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    });
    let agent = Agent::new(Arc::new(provider), Arc::new(chat)).tool(Arc::new(Adder));

    // NoopJournal keeps nothing; a JSONL, SQLite or PostgreSQL journal makes agents resumable.
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent).prompt("What is 1234 + 5678?").execute().await?;
    println!("{}", handle.join().await?.text());
    harness.shutdown().await;
    Ok(())
}
