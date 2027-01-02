//! A coding agent for an editor that speaks the Agent Client Protocol, version 1
//! (<https://agentclientprotocol.com>). The editor starts it and talks to it over stdin and stdout.
//! It has the read_file, write_file, edit and bash tools, and asks before each call but a read.
//!
//! Each ACP session is one agent running `Service`, journaled to the SQLite database named on the
//! command line. Several editors may use one database at a time. A session that is loaded again
//! replays its conversation, then goes on with a turn that was not over when its process stopped:
//! a call that was waiting for permission asks for it again.
//!
//! It supports text and resource links in a prompt, and no MCP servers: a session that names one is
//! refused.
//!
//! Usage: `acp-agent <journal.db>`
//!
//! Needs `HARNESS_MODEL` and an Anthropic credential; `examples/README.md` lists the variables.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Provider;
use harness_journal_sqlite::SqliteJournal;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::Turns;
use harness_tools::BashOptions;
use harness_tools::BashTool;
use harness_tools::EditTool;
use harness_tools::FileOptions;
use harness_tools::ReadFileOptions;
use harness_tools::ReadFileTool;
use harness_tools::WriteFileTool;

mod follow;
mod server;
mod session;
#[cfg(test)]
mod tests;

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args().nth(1).context("usage: acp-agent <journal.db>")?;
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider: Arc<dyn Provider> =
        Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?);
    let journal = SqliteJournal::open(path, Duration::from_secs(1), Duration::from_secs(5)).await?;
    let config = server::Config {
        journal: Arc::new(journal),
        agent: Box::new(move |cwd| coder(provider.clone(), cwd)),
        events: NonZeroUsize::new(4096).unwrap(),
    };
    server::serve(config, agent_client_protocol::Stdio::new()).await?;
    Ok(())
}

/// The agent of a session in the directory `cwd`.
fn coder(provider: Arc<dyn Provider>, cwd: &Path) -> Result<Agent> {
    let turns = Turns {
        // ACP has a stop reason for a reply that was cut off.
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(100),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    Ok(Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns)))))
        .instructions("You are a coding agent working in the user's editor.")
        .tool(Arc::new(ReadFileTool::new(cwd, ReadFileOptions::default())?))
        .tool(Arc::new(EditTool::new(cwd, FileOptions::default())?))
        .tool(Arc::new(WriteFileTool::new(cwd, FileOptions::default())?))
        .tool(Arc::new(BashTool::new(cwd, BashOptions::default())?)))
}
