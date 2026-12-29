//! An append the file system stops partway keeps nothing. The test limits the size of the files
//! its whole process may write, so it has a binary of its own.
#![cfg(unix)]

use std::sync::Arc;

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::event::Custom;
use harness_journal_jsonl::JsonlJournal;

/// Makes a write past `bytes` store what fits and then fail, or lifts the limit.
fn limit_file_size(bytes: Option<u64>) {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
        limit.rlim_cur = bytes.unwrap_or(limit.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
}

fn note(agent: AgentId) -> Arc<Event> {
    let (kind, data) = ("note".to_string(), serde_json::json!("x".repeat(1000)));
    Arc::new(Event::from(Custom { agent, kind, data, durable: true }))
}

#[tokio::test]
async fn an_append_stopped_partway_keeps_nothing_and_the_journal_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    for kept in 1..=5 {
        journal.append(&[note(agent)]).await.unwrap();
        let before = std::fs::read(&path).unwrap();
        // Room for part of the first record, or for the first and part of the second.
        limit_file_size(Some(before.len() as u64 + (kept - 1) * 600));
        let result = journal.append(&[note(agent), note(agent), note(agent)]).await;
        limit_file_size(None);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("nothing was appended"), "got: {error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let loaded = journal.load(agent).try_collect::<Vec<_>>().await.unwrap().len();
        assert_eq!(loaded as u64, kept);
    }
    drop(journal);
    let journal = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(journal.load(agent).try_collect::<Vec<_>>().await.unwrap().len(), 5);
}
