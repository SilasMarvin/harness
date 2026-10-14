//! Multi-agent example: a parent agent delegates a task to a
//! two-agent review conversation via the `review` tool. The
//! parent sees only the synthesis — author/reviewer message routing
//! and the sub-agent lifecycles are private to the orchestrator.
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
use harness_core::ModelParams;
use harness_core::Provider;
use harness_core::Text;
use harness_policies::Chat;

mod broadcast;
mod collaborate;
mod finish_review;
mod repo_context;

use collaborate::DEFAULT_REVIEW_SYSTEM_PROMPT;
use collaborate::ReviewTool;

mod printer;
use printer::print_events;

#[tokio::main]
async fn main() -> Result<()> {
    let prompt = std::env::args().nth(1).context("usage: collaborative-review <prompt>")?;

    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider: Arc<dyn Provider> = Arc::new(
        AnthropicBuilder::from_env()?.default_model(model).default_max_tokens(2048).build()?,
    );

    let params = ModelParams::default();

    let review =
        Arc::new(ReviewTool::new(provider.clone(), params.clone(), DEFAULT_REVIEW_SYSTEM_PROMPT));

    let agent = Agent::new(provider, Arc::new(Chat)).params(params).tool(review);

    let harness = Harness::builder().build();
    let printer = print_events(harness.subscribe(), "");

    let mut handle = harness.spawn(agent).prompt(&prompt).execute().await?;
    let message = handle.join().await?;

    for block in &message.content {
        if let Some(text) = block.as_any().downcast_ref::<Text>() {
            print!("{}", text.text);
        }
    }
    println!();

    harness.shutdown().await;
    printer.await?;
    Ok(())
}
