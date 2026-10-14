//! A terminal chat that survives restarts. A `Service` agent keeps the conversation in its history
//! and runs `Chat` on each delivery; `main` talks to it through an `Endpoint`, sending each line as
//! a request and printing the reply. End the chat with Ctrl-D.
//!
//! Every message is journaled to the JSONL file named on the command line. Run the example again
//! with the same file, after Ctrl-D or a crash, and it resumes the chat with its history. A line
//! whose answer was not journaled when the process stopped is answered on resume, but its
//! requester is gone, so the answer is not printed. Once the history reaches 100,000 tokens,
//! `Summarize` replaces all but its most recent 20,000 with a summary.
//!
//! Usage: `service-chat <journal.jsonl>`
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
use futures::TryStreamExt;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::ModelParams;
use harness_core::Provider;
use harness_core::text_content;
use harness_journal_jsonl::JsonlJournal;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::Summarize;
use harness_middleware::SummarizeConfig;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::Turns;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;

/// The chat agent's name, by which a later run finds it in the journal.
const CHAT: &str = "chat";

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args().nth(1).context("usage: service-chat <journal.jsonl>")?;
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider =
        Arc::new(AnthropicBuilder::from_env()?.model(model.clone()).max_tokens(16_000).build()?);
    let summarizer =
        Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(4_096).build()?);

    let journal = Arc::new(JsonlJournal::open(&path).await?);
    let harness = Harness::builder(journal.clone()).build();
    let mut handle = start(&harness, journal.as_ref(), chat_agent(provider, summarizer)).await?;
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

/// The chat agent: `provider` answers, and `summarizer` writes the summaries that compact its
/// history.
fn chat_agent(provider: Arc<dyn Provider>, summarizer: Arc<dyn Provider>) -> Agent {
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let summarize = Summarize::new(SummarizeConfig {
        provider: summarizer,
        trigger_tokens: 100_000,
        keep_recent_tokens: 20_000,
        params: ModelParams::new(),
        max_input_bytes: None,
        max_summary_bytes: 16 * 1024,
        timeout: Duration::from_secs(120),
        instructions: SUMMARY_INSTRUCTIONS.into(),
    });
    Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns)))))
        .name(CHAT)
        .instructions("You are a helpful assistant. Keep answers short.")
        .layer_context(Arc::new(summarize))
}

/// Resume the chat agent `journal` holds as `agent`, or spawn `agent` as a new chat if it holds
/// none.
async fn start(harness: &Harness, journal: &dyn Journal, agent: Agent) -> Result<AgentHandle> {
    let handle = match find_chat(journal).await? {
        Some(id) => harness.resume(id, agent).execute().await?,
        None => harness.spawn(agent).execute().await?,
    };
    println!("chat {}, history length {}", handle.id(), handle.snapshot().history.len());
    Ok(handle)
}

/// The agent first spawned under the name [`CHAT`] in `journal`. The journal also holds the
/// summarizer agents `Summarize` spawns.
async fn find_chat(journal: &dyn Journal) -> Result<Option<AgentId>> {
    let agents: Vec<AgentId> = journal.agents().try_collect().await?;
    for id in agents {
        let first = journal.load(id).try_next().await?;
        if let Some(record) = first
            && let Event::AgentSpawned(spawned) = &*record.event
            && spawned.name.as_deref() == Some(CHAT)
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use harness_testing::ScriptedProvider;
    use harness_testing::Step;

    use super::*;

    /// One run of the chat against the journal at `path`: start it, send `line`, and stop.
    async fn run(path: &std::path::Path, provider: Arc<ScriptedProvider>, line: &str) -> AgentId {
        let journal = Arc::new(JsonlJournal::open(path).await.unwrap());
        let harness = Harness::builder(journal.clone()).build();
        let summarizer = Arc::new(ScriptedProvider::new([]));
        let mut handle =
            start(&harness, journal.as_ref(), chat_agent(provider, summarizer)).await.unwrap();
        let reply = harness
            .endpoint()
            .request(handle.id(), text_content(line), Duration::from_secs(10))
            .await
            .unwrap();
        assert!(!reply.text().is_empty());
        handle.close();
        handle.join().await.unwrap();
        harness.shutdown().await;
        handle.id()
    }

    #[tokio::test]
    async fn a_second_run_resumes_the_chat_from_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");

        let first = Arc::new(ScriptedProvider::new([Step::text("Hello, Ada.")]));
        let id = run(&path, first, "My name is Ada.").await;

        let second = Arc::new(ScriptedProvider::new([Step::text("You are Ada.")]));
        assert_eq!(run(&path, second.clone(), "Who am I?").await, id);

        let seen: Vec<String> = second.requests()[0].messages.iter().map(|m| m.text()).collect();
        assert_eq!(
            seen,
            [
                "You are a helpful assistant. Keep answers short.",
                "My name is Ada.",
                "Hello, Ada.",
                "Who am I?"
            ]
        );
    }
}
