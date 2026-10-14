//! Minimal agent CLI: takes one prompt, runs an agent equipped with
//! read_file, write_file, edit, bash, and task tools, prints the final
//! assistant text. No flags, no streaming UI, no interactive loop —
//! just one prompt in, one response out.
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
use harness_tools::BashTool;
use harness_tools::EditFileTool;
use harness_tools::ReadFileTool;
use harness_tools::TaskTool;
use harness_tools::WriteFileTool;

mod printer;
use printer::print_events;

#[tokio::main]
async fn main() -> Result<()> {
    let prompt = std::env::args().nth(1).context("usage: agent-cli <prompt>")?;

    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider: Arc<dyn Provider> = Arc::new(
        AnthropicBuilder::from_env()?.default_model(model).default_max_tokens(2048).build()?,
    );

    let params = ModelParams::default();
    let cwd = std::env::current_dir()?;

    let sub = Agent::new(provider.clone(), Arc::new(Chat))
        .params(params.clone())
        .tool(Arc::new(ReadFileTool::new(&cwd)?))
        .tool(Arc::new(EditFileTool::new(&cwd)?))
        .tool(Arc::new(WriteFileTool::new(&cwd)?))
        .tool(Arc::new(BashTool::new(&cwd)?));
    let task = Arc::new(TaskTool::new(
        "task",
        "Hand a self-contained task to a sub-agent that can read, edit and write files and run \
         shell commands in the working directory, and get its final reply.",
        sub,
    ));

    let agent = Agent::new(provider.clone(), Arc::new(Chat))
        .params(params)
        .tool(Arc::new(ReadFileTool::new(&cwd)?))
        .tool(Arc::new(EditFileTool::new(&cwd)?))
        .tool(Arc::new(WriteFileTool::new(&cwd)?))
        .tool(Arc::new(BashTool::new(&cwd)?))
        .tool(task);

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
