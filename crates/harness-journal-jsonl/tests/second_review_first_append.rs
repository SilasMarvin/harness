//! A crash during the journal's first append.

use std::sync::Arc;

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::event::Custom;
use harness_journal_jsonl::JsonlJournal;
use serde_json::json;

const PAGE: usize = 4096;

/// A file system may have written some pages of an append and not others when the machine stops.
/// The missing ones read as zeros.
#[tokio::test]
async fn a_first_append_whose_first_page_is_a_hole_leaves_an_empty_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let note = |text: String| {
        let data = json!(text);
        Arc::new(Event::from(Custom { agent, kind: "note".into(), data, durable: true }))
    };
    let journal = JsonlJournal::open(&path).await.unwrap();
    journal.append(&[note("x".repeat(3 * PAGE))]).await.unwrap();
    drop(journal);

    let mut bytes = std::fs::read(&path).unwrap();
    bytes[..PAGE].fill(0);
    std::fs::write(&path, &bytes).unwrap();

    let journal = JsonlJournal::open(&path).await.unwrap_or_else(|e| panic!("{e}"));
    let agents: Vec<AgentId> = journal.agents().try_collect().await.unwrap();
    assert!(agents.is_empty());
    journal.append(&[note("next".into())]).await.unwrap();
}
