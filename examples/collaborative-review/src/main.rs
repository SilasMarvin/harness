//! Multi-agent example: a parent agent delegates a task to a conversation between two symmetric
//! reviewers, `reviewer-1` and `reviewer-2`, via the `review` tool. The parent sees only the
//! synthesis; the reviewers' messages to each other and their lifecycles stay inside the tool.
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
use harness_core::Provider;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Turns;

mod broadcast;
mod collaborate;
mod finish_review;
mod repo_context;

use collaborate::DEFAULT_REVIEW_SYSTEM_PROMPT;
use collaborate::ReviewTool;

#[path = "../../agent-cli/src/printer.rs"]
mod printer;
use printer::print_events;

#[tokio::main]
async fn main() -> Result<()> {
    let prompt = std::env::args().nth(1).context("usage: collaborative-review <prompt>")?;

    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider: Arc<dyn Provider> =
        Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?);

    let review = Arc::new(ReviewTool::new(provider.clone(), DEFAULT_REVIEW_SYSTEM_PROMPT));
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let agent = Agent::new(provider, Arc::new(Chat::new(turns))).name("main").tool(review);

    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let printer = print_events(harness.subscribe(NonZeroUsize::new(1024).unwrap()));

    let mut handle = harness.spawn(agent).prompt(&prompt).execute().await?;
    let message = handle.join().await?;

    println!("{}", message.text());

    harness.shutdown().await;
    printer.await?;
    Ok(())
}
