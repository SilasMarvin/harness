//! Offline rolling-summary composition using scripted providers; no credentials or network.
use std::sync::Arc;

use harness_core::Agent;
use harness_core::ContextCheckpoint;
use harness_core::Harness;
use harness_core::Message;
use harness_middleware::Summarize;
use harness_policies::Chat;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let summarizer = ScriptedProvider::new([Step::text(
        "The user requested a draft itinerary. It remains pending; the assistant only acknowledged it.",
    )]);
    let agent = Agent::new(
        ScriptedProvider::new([Step::text("I will include a quiet afternoon.")]),
        Arc::new(Chat),
    )
    .instructions("Be concise and preserve outstanding requests.")
    .layer_context(Arc::new(
        Summarize::new(summarizer.clone(), 0).keep_recent_tokens(0).keep_latest_user(),
    ));
    let mut handle = harness
        .spawn(agent)
        .history(vec![
            Arc::new(Message::user("Please draft an itinerary.")),
            Arc::new(Message::assistant("I will draft it.")),
            Arc::new(Message::user("Include a quiet afternoon.")),
            Arc::new(Message::assistant("I will leave the afternoon free.")),
        ])
        .execute()
        .await?;
    println!("Answer: {}", handle.join().await?.text());
    let checkpoints = journal
        .records()
        .into_iter()
        .filter(|r| {
            r.event.agent() == Some(handle.id()) && r.event.as_any().is::<ContextCheckpoint>()
        })
        .count();
    println!("Summary model calls: {}; parent checkpoints: {checkpoints}", summarizer.calls());
    for message in &handle.snapshot().messages {
        println!("{:?}: {}", message.role, message.text());
    }
    harness.shutdown().await;
    Ok(())
}
