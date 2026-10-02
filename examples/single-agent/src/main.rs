//! Minimal example: one provider, one prompt, one turn.
//!
//! Environment:
//! - `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (one required): sent as `x-api-key` or as a
//!   bearer token
//! - `ANTHROPIC_BASE_URL` (optional): Anthropic-compatible endpoint
//! - `HARNESS_MODEL` (required): model id

use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::Text;
use harness_middleware::Budget;
use harness_middleware::TurnLimit;
use harness_policies::Chat;

#[tokio::main]
async fn main() -> Result<()> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider = Arc::new(
        AnthropicBuilder::from_env()?.default_model(model).default_max_tokens(2048).build()?,
    );
    let harness = Harness::builder().build();

    let prompt =
        std::env::args().nth(1).unwrap_or_else(|| "Say hello in one short sentence.".to_string());

    let budget = Arc::new(Budget::new().max_tokens(100_000));
    let agent = Agent::new(provider, Arc::new(Chat))
        .layer_model(budget)
        .layer_model(Arc::new(TurnLimit::new(16)));

    let mut handle = harness.spawn(agent).prompt(&prompt).execute().await?;
    let message = handle.join().await?;

    for block in &message.content {
        if let Some(text) = block.as_any().downcast_ref::<Text>() {
            println!("{}", text.text);
        }
    }
    Ok(())
}
