//! Agents run against the real APIs: a conversation that moves between Gemini and Claude, and one
//! that is summarized in the middle of a tool loop. These tests cost money, so they run only when
//! asked for:
//!
//! ```sh
//! cargo test -p harness-gemini --test live_agents -- --ignored
//! ```
//!
//! They need `GEMINI_API_KEY`, and the first also `ANTHROPIC_API_KEY`. `HARNESS_MODEL` names the
//! Gemini model, `gemini-helium` if it is unset.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Cx;
use harness_core::Effort;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolError;
use harness_gemini::GeminiBuilder;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::Summarize;
use harness_middleware::SummarizeOptions;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use schemars::JsonSchema;
use serde::Deserialize;

fn gemini() -> Arc<dyn Provider> {
    let model = std::env::var("HARNESS_MODEL").unwrap_or_else(|_| "gemini-helium".into());
    let builder = GeminiBuilder::from_env().unwrap().model(model).max_tokens(4000);
    Arc::new(builder.build().unwrap())
}

fn claude() -> Arc<dyn Provider> {
    let builder = AnthropicBuilder::from_env().unwrap().model("claude-haiku-5-5").max_tokens(4000);
    Arc::new(builder.build().unwrap())
}

const CODES: [&str; 4] = ["4182", "7319", "5530", "2964"];

/// Reads a logbook, each page of which has a code and is long enough to be worth summarizing.
struct ReadPage;

#[derive(Deserialize, JsonSchema)]
struct Page {
    /// From 1.
    number: usize,
}

impl Tool for ReadPage {
    type Input = Page;
    type Output = String;

    fn name(&self) -> &str {
        "read_page"
    }

    fn description(&self) -> &str {
        "Read one page of the logbook."
    }

    async fn call(&self, Page { number }: Page, _: Cx) -> Result<String, ToolError> {
        let code = number.checked_sub(1).and_then(|at| CODES.get(at));
        let code = code.ok_or_else(|| ToolError::message("there is no such page"))?;
        let filler = "The weather was calm and nothing else happened on this day. ".repeat(20);
        let next = match number < CODES.len() {
            true => "The log goes on on the next page.",
            false => "This is the last page.",
        };
        Ok(format!("Page {number}. The code of this page is {code}. {filler}{next}"))
    }
}

fn agent(provider: Arc<dyn Provider>, effort: Effort) -> Agent {
    let chat = Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(12),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::MIN,
    });
    Agent::new(provider, Arc::new(chat))
        .instructions("Call read_page for one page at a time.")
        .params(ModelParams::new().effort(effort))
        .tool(Arc::new(ReadPage))
}

/// Whether `messages` hold reasoning that `api` wrote.
fn reasoned(messages: &[Arc<Message>], api: &str) -> bool {
    let thoughts = messages.iter().flat_map(|m| &m.content).filter_map(Block::as_thinking);
    thoughts.into_iter().any(|thought| thought.api.as_deref() == Some(api))
}

#[tokio::test]
#[ignore = "calls the APIs"]
async fn a_conversation_moves_between_claude_and_gemini() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let claude = || agent(claude(), Effort::High);
    let gemini = || agent(gemini(), Effort::Low);
    let ask = |page| format!("What is the code of page {page}? Think about it before you read it.");

    let mut handle = harness.spawn(claude()).prompt(ask(1)).execute().await.unwrap();
    assert!(handle.join().await.unwrap().text().contains(CODES[0]));
    for (page, next) in [(2, gemini()), (3, claude()), (4, gemini())] {
        handle = harness.resume(handle.id(), next).prompt(ask(page)).execute().await.unwrap();
        assert!(handle.join().await.unwrap().text().contains(CODES[page - 1]));
    }
    let recall = "List the codes of all the pages so far. Read nothing again.";
    handle = harness.resume(handle.id(), claude()).prompt(recall).execute().await.unwrap();
    let answer = handle.join().await.unwrap().text();
    assert!(CODES.iter().all(|code| answer.contains(code)), "{answer}");

    let history = &handle.snapshot().history;
    assert!(reasoned(history, "anthropic") && reasoned(history, "gemini"), "{history:#?}");
    harness.shutdown().await;
}

#[tokio::test]
#[ignore = "calls the API"]
async fn a_tool_loop_goes_on_after_a_summary_in_the_middle_of_it() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let summarize = Summarize::new(SummarizeOptions {
        provider: gemini(),
        trigger_tokens: 600,
        keep_recent_tokens: 1,
        params: ModelParams::new().effort(Effort::Low),
        max_input_bytes: None,
        max_summary_bytes: 20_000,
        timeout: Duration::from_secs(120),
        instructions: SUMMARY_INSTRUCTIONS.into(),
    });
    let agent = agent(gemini(), Effort::Low).layer_context(Arc::new(summarize));
    let prompt = "Read the whole logbook, page by page, and give me the code of every page.";
    let handle = harness.spawn(agent).prompt(prompt).execute().await.unwrap();
    let answer = handle.join().await.unwrap().text();
    assert!(CODES.iter().all(|code| answer.contains(code)), "{answer}");

    let records = journal.records();
    let kept_a_thought = records.iter().any(|record| match &*record.event {
        Event::ContextCheckpoint(checkpoint) => reasoned(&checkpoint.messages, "gemini"),
        _ => false,
    });
    assert!(kept_a_thought, "no summary in the middle of the loop");
    harness.shutdown().await;
}
