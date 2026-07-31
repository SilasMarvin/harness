use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Harness;
use harness_core::Limits;
use middleware::budget::Budget;
use provider_anthropic::Anthropic;
use provider_anthropic::AuthHeader;

#[tokio::main]
async fn main() -> Result<()> {
    let api_key = std::env::var("MINIMAX_API_KEY")
        .or_else(|_| std::env::var("ANTHROPIC_API_KEY"))
        .context("set MINIMAX_API_KEY or ANTHROPIC_API_KEY")?;

    let provider = Anthropic::builder()
        .api_key(api_key)
        .base_url("https://api.minimax.io/anthropic")
        .default_model("MiniMax-M3")
        .default_max_tokens(2048)
        .auth_header(AuthHeader::Bearer)
        .build();

    let harness = Harness::builder().build();

    let prompt =
        std::env::args().nth(1).unwrap_or_else(|| "Say hello in one short sentence.".to_string());

    let budget = Arc::new(Budget::new(Limits::default()));
    let agent =
        Agent::new(provider, Arc::new(Chat)).layer_model(budget.clone()).layer_spawn(budget);

    let handle = harness.spawn(agent, harness_core::Seed::Prompt(prompt.clone())).execute().await?;
    let message = handle.join().await?;

    for block in &message.content {
        if let Some(text) = block.as_any().downcast_ref::<harness_core::Text>() {
            println!("{}", text.text);
        }
    }
    Ok(())
}
