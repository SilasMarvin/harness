//! Multi-agent example: a parent agent delegates a task to a
//! two-agent review conversation via the `review` tool. The
//! parent sees only the synthesis — author/reviewer message routing
//! and the sub-agent lifecycles are private to the orchestrator.

use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Harness;
use harness_core::ModelParams;
use harness_core::Text;
use provider_anthropic::Anthropic;
use provider_anthropic::AuthHeader;

mod broadcast;
mod collaborate;
mod finish_review;
mod repo_context;

use collaborate::DEFAULT_REVIEW_SYSTEM_PROMPT;
use collaborate::review_tool;

mod observer;
use observer::print_observer;

#[tokio::main]
async fn main() -> Result<()> {
    let prompt = std::env::args().nth(1).context("usage: collaborative-review <prompt>")?;

    let api_key = std::env::var("MINIMAX_API_KEY")
        .or_else(|_| std::env::var("ANTHROPIC_API_KEY"))
        .context("set MINIMAX_API_KEY or ANTHROPIC_API_KEY")?;

    let provider: Arc<dyn harness_core::Provider> = Anthropic::builder()
        .api_key(api_key)
        .base_url("https://api.minimax.io/anthropic")
        .default_model("MiniMax-M3")
        .default_max_tokens(2048)
        .auth_header(AuthHeader::Bearer)
        .build();

    let params = ModelParams::default();

    let review = review_tool(provider.clone(), params.clone(), DEFAULT_REVIEW_SYSTEM_PROMPT);

    let agent = Agent::new(provider, Arc::new(Chat)).params(params).tool(review);

    let harness = Harness::builder().observer(print_observer("")).build();

    let handle = harness.spawn(agent, harness_core::Seed::Prompt(prompt.clone())).execute().await?;
    let message = handle.join().await?;

    for block in &message.content {
        if let Some(text) = block.as_any().downcast_ref::<Text>() {
            print!("{}", text.text);
        }
    }
    println!();

    harness.shutdown().await;
    Ok(())
}
