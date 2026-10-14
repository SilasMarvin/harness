//! Minimal example: one provider, one prompt, one turn.
//!
//! Environment:
//! - `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (one required): sent as `x-api-key` or as a
//!   bearer token
//! - `ANTHROPIC_BASE_URL` (optional): Anthropic-compatible endpoint
//! - `HARNESS_MODEL` (required): model id

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_middleware::Budget;
use harness_middleware::TurnLimit;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Turns;

#[tokio::main]
async fn main() -> Result<()> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider = Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?);
    let harness = Harness::builder(Arc::new(NoopJournal)).build();

    let prompt =
        std::env::args().nth(1).unwrap_or_else(|| "Say hello in one short sentence.".to_string());

    let budget = Arc::new(Budget::new().max_tokens(100_000));
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let agent = Agent::new(provider, Arc::new(Chat::new(turns)))
        .layer_model(budget)
        .layer_model(Arc::new(TurnLimit::new(16)));

    let mut handle = harness.spawn(agent).prompt(&prompt).execute().await?;
    let message = handle.join().await?;

    println!("{}", message.text());
    harness.shutdown().await;
    Ok(())
}
