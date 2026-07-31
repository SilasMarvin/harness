//! Interactive ratatui chat that wires the `plugin-subagent` plugin:
//! the root agent has the `researcher` tool available and `SubAgentUi`
//! opens a viewer modal whenever the model spawns a sub-agent.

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
use tools::ReadFileTool;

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

    let mut tui = Tui::builder();

    // Root agent: mailbox-driven, tool-looping `Interactive` policy.
    let root = Agent::new(provider.clone(), Arc::new(Interactive))
        .params(params)
        .tool(ReadFileTool::new())
        .tool(BashTool::new());

    // `plugin_subagent::install` adds the `researcher` tool to the agent
    // and registers `SubAgentUi` with the TUI in one call.
    let root = plugin_subagent::install(root, &mut tui, provider);

    let harness = Harness::builder().build();
    // `Seed::History(Vec::new())` spawns the agent with no first
    // user message; the Interactive policy blocks on
    // `next_signal().await` until the user types (matches
    // `agent-cli`'s pattern).
    let root_handle =
        harness.spawn(root, harness_core::Seed::History(Vec::new())).execute().await?;

    tui.panel(Box::new(ConversationPanel::new(root_handle.id)));
    tui.panel(Box::new(AgentTreePanel::new(root_handle.id)));
    tui.panel(Box::new(StatusBar::new()));
    tui.build(&harness).run().await?;

    harness.shutdown().await;
    Ok(())
}
