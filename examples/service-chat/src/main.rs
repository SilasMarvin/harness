//! A terminal chat that survives restarts. A `Service` agent keeps the conversation in its history
//! and runs `Chat` on each delivery; `main` talks to it through an `Endpoint`, sending each line as
//! a request and printing the reply. End the chat with Ctrl-D.
//!
//! Every message is journaled to the JSONL file named on the command line. Run the example again
//! with the same file, after Ctrl-D or a crash, and it resumes the chat with its history. A line
//! whose answer was not journaled when the process stopped is not answered on resume; type it
//! again. Once the history reaches 100,000 tokens, `Summarize` replaces all but its most recent
//! 20,000 with a summary.
//!
//! Every run on one journal draws on one budget of 2,000,000 tokens, summaries included: a run
//! starts its `Budget` from what the journal says earlier runs spent, and once the budget is spent
//! every line is answered with an error.
//!
//! Usage: `service-chat <journal.jsonl>`
//!
//! Needs `HARNESS_MODEL` and an Anthropic credential; `examples/README.md` lists the variables.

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
use harness_middleware::Budget;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::Summarize;
use harness_middleware::SummarizeOptions;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::Notice;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::Turns;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;

/// The chat agent's name, by which a later run finds it in the journal.
const CHAT: &str = "chat";

/// Tokens every run on one journal may spend together.
const MAX_TOKENS: u64 = 2_000_000;

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args().nth(1).context("usage: service-chat <journal.jsonl>")?;
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider =
        Arc::new(AnthropicBuilder::from_env()?.model(model.clone()).max_tokens(16_000).build()?);
    let summarizer =
        Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(4_096).build()?);

    let journal = Arc::new(JsonlJournal::open(&path).await?);
    let harness = harness(journal.clone(), MAX_TOKENS).await?;
    let handle = start(&harness, journal.as_ref(), chat_agent(provider, summarizer)).await?;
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
    handle.close_inbox();
    handle.join().await?;
    harness.shutdown().await;
    Ok(())
}

/// A runtime on `journal` whose model calls share a budget of `max_tokens`, of which what every
/// agent in the journal spent is already spent.
async fn harness(journal: Arc<JsonlJournal>, max_tokens: u64) -> Result<Harness> {
    let mut records = Vec::new();
    let agents: Vec<AgentId> = journal.agents().try_collect().await?;
    for agent in agents {
        records.extend(journal.load(agent).try_collect::<Vec<_>>().await?);
    }
    let spent = harness_core::usage(records).tokens.total();
    let budget = Arc::new(Budget::new().max_total_tokens(max_tokens, spent));
    Ok(Harness::builder(journal).layer_model(budget).build())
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
        on_refused: OnRefused::LeaveOut(Notice::new(|_, _| {
            "[This was left out: the model could not read it, or the conversation was too long.]"
                .into()
        })),
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let summarize = Summarize::new(SummarizeOptions {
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
    use harness_testing::PreservedThinking;
    use harness_testing::ScriptedProvider;
    use harness_testing::Step;

    use super::*;

    /// One run of the chat against the journal at `path` with a budget of `max_tokens`: start
    /// it, send `line`, and stop. Returns the chat's id and the reply's text.
    async fn run_with(
        path: &std::path::Path,
        provider: Arc<ScriptedProvider>,
        line: &str,
        max_tokens: u64,
    ) -> (AgentId, harness_core::Result<String>) {
        let journal = Arc::new(JsonlJournal::open(path).await.unwrap());
        let harness = harness(journal.clone(), max_tokens).await.unwrap();
        let provider = Arc::new(PreservedThinking::new(provider));
        let summarizer = Arc::new(ScriptedProvider::new([]));
        let handle =
            start(&harness, journal.as_ref(), chat_agent(provider, summarizer)).await.unwrap();
        let reply = harness
            .endpoint()
            .request(handle.id(), text_content(line), Duration::from_secs(10))
            .await
            .map(|reply| reply.text());
        handle.close_inbox();
        handle.join().await.unwrap();
        harness.shutdown().await;
        (handle.id(), reply)
    }

    /// One run of the chat with [`MAX_TOKENS`], which must answer `line`.
    async fn run(path: &std::path::Path, provider: Arc<ScriptedProvider>, line: &str) -> AgentId {
        let (id, reply) = run_with(path, provider, line, MAX_TOKENS).await;
        assert!(!reply.unwrap().is_empty());
        id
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

    #[tokio::test]
    async fn a_run_counts_what_earlier_runs_spent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let used =
            harness_core::Usage { input_tokens: 60, output_tokens: 20, ..Default::default() };
        let answer = |text: &str| Arc::new(ScriptedProvider::new([Step::text(text).usage(used)]));

        let (_, reply) = run_with(&path, answer("Hello, Ada."), "My name is Ada.", 100).await;
        assert_eq!(reply.unwrap(), "Hello, Ada.");
        let (_, reply) = run_with(&path, answer("You are Ada."), "Who am I?", 100).await;
        assert_eq!(reply.unwrap(), "You are Ada.", "80 spent of 100 admits one more call");

        let third = answer("unreachable");
        let (_, reply) = run_with(&path, third.clone(), "Still there?", 100).await;
        assert!(reply.is_err(), "160 spent of 100: {reply:?}");
        assert_eq!(third.calls(), 0);
    }
}
