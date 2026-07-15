//! Interactive ratatui chat. Spawns one Interactive-policy agent equipped
//! with `read_file`, `edit_file`, `bash`, and the optional `task` subagent
//! tool, then runs the TUI with conversation / agent tree / status bar.

use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use frontend_tui::Tui;
use frontend_tui::builtins::AgentTreePanel;
use frontend_tui::builtins::ConversationPanel;
use frontend_tui::builtins::StatusBar;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::Interactive;
use harness_core::ModelParams;
use provider_anthropic::Anthropic;
use provider_anthropic::AuthHeader;
use tools::BashTool;
use tools::EditFileTool;
use tools::ReadFileTool;
use tools::task_tool;

#[tokio::main]
async fn main() -> Result<()> {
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

    // Subagent for the optional `task` tool. Uses the default `Chat` policy
    // because it is one-shot when invoked as a tool — the parent gets the
    // sub-agent's final message as the tool result and continues.
    let sub = Agent::new(provider.clone(), Arc::new(harness_core::Chat))
        .params(params.clone())
        .tool(ReadFileTool::new())
        .tool(EditFileTool::new())
        .tool(BashTool::new());

    // Root agent: mailbox-driven, tool-looping `Interactive` policy. The TUI
    // input box is the only source of user input — Enter posts a `Deliver`
    // signal; tool calls auto-continue within each turn.
    let agent = Agent::new(provider, Arc::new(Interactive))
        .params(params)
        .tool(ReadFileTool::new())
        .tool(EditFileTool::new())
        .tool(BashTool::new())
        .tool(task_tool(sub));

    let harness = Harness::builder().build();
    let root = harness.spawn(agent).execute().await?;

    let mut tui = Tui::builder();
    tui.panel(Box::new(ConversationPanel::new(root.id)))
        .panel(Box::new(AgentTreePanel::new(root.id)))
        .panel(Box::new(StatusBar::new()));
    tui.build(&harness).run().await?;

    harness.shutdown().await;
    Ok(())
}
