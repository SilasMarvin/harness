//! Minimal agent CLI: takes one prompt, runs an agent equipped with
//! read_file, edit_file, bash, and task tools, prints the final
//! assistant text. No flags, no streaming UI, no interactive loop —
//! just one prompt in, one response out.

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
use tools::BashTool;
use tools::EditFileTool;
use tools::ReadFileTool;
use tools::task_tool;

mod observer;
use observer::print_observer;

#[tokio::main]
async fn main() -> Result<()> {
    let prompt = std::env::args().nth(1).context("usage: agent-cli <prompt>")?;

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

    let sub = Agent::new(provider.clone(), Arc::new(Chat))
        .params(params.clone())
        .tool(ReadFileTool::new())
        .tool(EditFileTool::new())
        .tool(BashTool::new());
    let task = task_tool(sub);

    let agent = Agent::new(provider.clone(), Arc::new(Chat))
        .params(params)
        .tool(ReadFileTool::new())
        .tool(EditFileTool::new())
        .tool(BashTool::new())
        .tool(task);

    let harness = Harness::builder().observer(print_observer("")).build();

    let handle = harness.spawn(agent).prompt(&prompt).execute().await?;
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
