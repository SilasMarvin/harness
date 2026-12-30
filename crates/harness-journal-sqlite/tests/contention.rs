//! Several journals appending to one database at once.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::event::Custom;
use harness_journal_sqlite::SqliteJournal;

fn note() -> Arc<Event> {
    let data = serde_json::Value::Null;
    Arc::new(Event::from(Custom {
        agent: AgentId::new(),
        kind: "note".into(),
        data,
        durable: true,
    }))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_journal_that_always_appends_does_not_keep_another_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let (poll_interval, busy_timeout) = (Duration::from_secs(60), Duration::from_secs(2));
    let open = || SqliteJournal::open(&path, poll_interval, busy_timeout);
    let (busy, other) = (open().await.unwrap(), open().await.unwrap());
    // Every append holds the lock for a while, as one does on a slow disk.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER slow AFTER INSERT ON harness_records BEGIN
            INSERT INTO harness_consumer_cursors
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
            SELECT 'slow', max(i) FROM n WHERE true
            ON CONFLICT(name) DO NOTHING;
        END",
    )
    .unwrap();
    let done = Arc::new(AtomicBool::new(false));
    // One of these always waits to write when another has written.
    let appending = (0..4).map(|_| {
        let (busy, done) = (busy.clone(), done.clone());
        tokio::spawn(async move {
            while !done.load(Ordering::Relaxed) {
                busy.append(&[note()]).await.unwrap();
            }
        })
    });
    let appending: Vec<_> = appending.collect();
    while busy.head().borrow().as_ref().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for _ in 0..5 {
        other.append(&[note()]).await.unwrap();
    }
    done.store(true, Ordering::Relaxed);
    for appending in appending {
        appending.await.unwrap();
    }
}
