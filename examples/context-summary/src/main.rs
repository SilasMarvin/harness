//! Offline rolling-summary composition using scripted providers; no credentials or network.
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::Summarize;
use harness_middleware::SummarizeConfig;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let summarizer = Arc::new(ScriptedProvider::new([Step::text(
        "The user requested a draft itinerary. It remains pending; the assistant only acknowledged it.",
    )]));
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new([Step::text("I will include a quiet afternoon.")])),
        Arc::new(Chat::new(turns)),
    )
    .instructions("Be concise and preserve outstanding requests.")
    .layer_context(Arc::new(Summarize::new(SummarizeConfig {
        provider: summarizer.clone(),
        trigger_tokens: 0,
        keep_recent_tokens: 0,
        params: ModelParams::new(),
        max_input_bytes: None,
        max_summary_bytes: 8 * 1024,
        timeout: Duration::from_secs(30),
        instructions: SUMMARY_INSTRUCTIONS.into(),
    })));
    let mut handle = harness
        .spawn(agent)
        .seed(vec![
            Arc::new(Message::user("Please draft an itinerary.")),
            Arc::new(Message::assistant("I will draft it.")),
            Arc::new(Message::user("Include a quiet afternoon.")),
        ])
        .execute()
        .await?;
    println!("Answer: {}", handle.join().await?.text());
    let checkpoints = journal
        .records()
        .into_iter()
        .filter(|r| {
            r.event.agent() == Some(handle.id()) && matches!(*r.event, Event::ContextCheckpoint(_))
        })
        .count();
    println!("Summary model calls: {}; parent checkpoints: {checkpoints}", summarizer.calls());
    for message in &handle.snapshot().history {
        println!("{:?}: {}", message.role, message.text());
    }
    harness.shutdown().await;
    Ok(())
}
