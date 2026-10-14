//! A multi-turn terminal chat. A `Service` agent keeps the conversation in its history and runs
//! `Chat` on each delivery; `main` talks to it through an `Endpoint`, sending each line as a
//! request and printing the reply. End the chat with Ctrl-D.
//!
//! Environment:
//! - `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (one required): sent as `x-api-key` or as a
//!   bearer token
//! - `ANTHROPIC_BASE_URL` (optional): Anthropic-compatible endpoint
//! - `HARNESS_MODEL` (required): model id

use std::io::Write as _;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::text_content;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::Turns;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;

#[tokio::main]
async fn main() -> Result<()> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider = Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?);

    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let agent = Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns)))))
        .instructions("You are a helpful assistant. Keep answers short.");

    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut handle = harness.spawn(agent).execute().await?;
    let me = harness.endpoint();

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("> ");
        std::io::stdout().flush()?;
        let Some(line) = lines.next_line().await? else {
            println!();
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = me.request(handle.id(), text_content(line), Duration::from_secs(300));
        match reply.await {
            Ok(reply) => println!("{}", reply.text()),
            Err(e) => eprintln!("error: {e}"),
        }
    }

    // Closing the inbox ends the service once it has served what is queued.
    handle.close();
    handle.join().await?;
    harness.shutdown().await;
    Ok(())
}
