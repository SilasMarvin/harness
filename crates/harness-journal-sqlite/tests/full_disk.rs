//! An append the file system stops partway keeps nothing. The test limits the size of the files
//! its whole process may write, so it has a binary of its own.
#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::event::Custom;
use harness_journal_sqlite::SqliteJournal;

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

async fn open(path: &std::path::Path) -> SqliteJournal {
    SqliteJournal::open(path, Duration::from_secs(60), Duration::from_secs(5)).await.unwrap()
}

#[tokio::test]
async fn an_append_stopped_partway_keeps_nothing_and_the_journal_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let log = dir.path().join("journal.db-wal");
    let agent = AgentId::new();
    let journal = open(&path).await;
    // The limit applies to the journal's other files too, so its log must be the largest.
    journal.append(&(0..200).map(|_| note(agent)).collect::<Vec<_>>()).await.unwrap();
    let mut kept = 200;
    for room in [0, 10, 24, 3_000, 4_120, 9_000] {
        let written = std::fs::metadata(&log).unwrap().len();
        limit_file_size(Some(written + room));
        let result = journal.append(&(0..12).map(|_| note(agent)).collect::<Vec<_>>()).await;
        limit_file_size(None);
        assert!(result.is_err(), "room for {room} bytes");
        let load = async |journal: &SqliteJournal| {
            journal.load(agent).try_collect::<Vec<_>>().await.unwrap().len()
        };
        assert_eq!(load(&journal).await, kept, "room for {room} bytes");
        journal.append(&[note(agent)]).await.unwrap();
        kept += 1;
        assert_eq!(load(&open(&path).await).await, kept, "room for {room} bytes");
    }
}
