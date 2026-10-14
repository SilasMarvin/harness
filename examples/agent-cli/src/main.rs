//! A coding agent for one prompt: an agent with the read_file, write_file, edit and bash tools,
//! and a task tool that hands work to a sub-agent with the same tools and a fresh context. Every
//! event is printed to stderr as it happens, with the replies streamed; the final reply goes to
//! stdout.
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
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::TaskTool;
use harness_tools::WriteFileTool;

mod printer;
use printer::print_events;

#[tokio::main]
async fn main() -> Result<()> {
    let prompt = std::env::args().nth(1).context("usage: agent-cli <prompt>")?;

    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider: Arc<dyn Provider> =
        Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?);

    let cwd = std::env::current_dir()?;

    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let sub = Agent::new(provider.clone(), Arc::new(Chat::new(turns.clone())))
        .name("worker")
        .tool(Arc::new(ReadFileTool::new(&cwd, ReadFileOptions::default())?))
        .tool(Arc::new(EditFileTool::new(&cwd, FileOptions::default())?))
        .tool(Arc::new(WriteFileTool::new(&cwd, FileOptions::default())?))
        .tool(Arc::new(BashTool::new(&cwd, BashOptions::default())?));
    let task = Arc::new(TaskTool::new(
        "task",
        "Hand a self-contained task to a sub-agent that can read, edit and write files and run \
         shell commands in the working directory, and get its final reply.",
        sub,
    ));

    let agent = Agent::new(provider.clone(), Arc::new(Chat::new(turns)))
        .name("main")
        .tool(Arc::new(ReadFileTool::new(&cwd, ReadFileOptions::default())?))
        .tool(Arc::new(EditFileTool::new(&cwd, FileOptions::default())?))
        .tool(Arc::new(WriteFileTool::new(&cwd, FileOptions::default())?))
        .tool(Arc::new(BashTool::new(&cwd, BashOptions::default())?))
        .tool(task);

    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let printer = print_events(harness.subscribe(NonZeroUsize::new(1024).unwrap()));

    let mut handle = harness.spawn(agent).prompt(&prompt).execute().await?;
    let message = handle.join().await?;

    println!("{}", message.text());

    harness.shutdown().await;
    printer.await?;
    Ok(())
}
