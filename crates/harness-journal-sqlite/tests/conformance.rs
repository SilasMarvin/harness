//! The journal does what core's `Journal` and `JournalRead` promise.

use std::sync::Arc;
use std::time::Duration;

use harness_journal_sqlite::SqliteJournal;
use harness_testing::JournalStore;

struct Store(tempfile::TempDir);

#[async_trait::async_trait]
impl JournalStore for Store {
    type Journal = SqliteJournal;
    async fn open(&self) -> Arc<SqliteJournal> {
        let path = self.0.path().join("journal.db");
        let journal = SqliteJournal::open(path, Duration::from_millis(10), Duration::from_secs(30));
        Arc::new(journal.await.unwrap())
    }
    fn shared(&self) -> bool {
        true
    }
}

fn store() -> Store {
    Store(tempfile::tempdir().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn it_does_what_a_journal_promises() {
    harness_testing::check_journal(store).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_reads_as_a_followed_journal_promises() {
    harness_testing::check_journal_read(store).await;
}
