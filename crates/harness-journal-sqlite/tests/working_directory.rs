//! A journal opened by a relative path keeps working after the process changes directory. The test
//! changes it for its whole process, so it has a binary of its own.

use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::event::Custom;
use harness_journal_sqlite::SqliteJournal;

#[tokio::test]
async fn a_journal_opened_by_relative_path_survives_a_change_of_directory() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::env::set_current_dir(dir.path()).unwrap();
    let journal = SqliteJournal::open("journal", Duration::from_secs(1), Duration::from_secs(5))
        .await
        .unwrap();
    let agent = AgentId::new();
    let (kind, data) = ("note".to_string(), serde_json::json!(1));
    let note = Arc::new(Event::from(Custom { agent, kind, data, durable: true }));
    journal.append(std::slice::from_ref(&note)).await.unwrap();
    std::env::set_current_dir(other.path()).unwrap();
    journal.append(&[note]).await.unwrap();
    assert_eq!(journal.load(agent).try_collect::<Vec<_>>().await.unwrap().len(), 2);
    assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0, "nothing written elsewhere");
}
