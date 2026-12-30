//! The journal does what core's `Journal` promises.

use std::sync::Arc;

use harness_journal_jsonl::JsonlJournal;
use harness_testing::JournalStore;

struct Store(tempfile::TempDir);

#[async_trait::async_trait]
impl JournalStore for Store {
    type Journal = JsonlJournal;
    async fn open(&self) -> Arc<JsonlJournal> {
        Arc::new(JsonlJournal::open(self.0.path().join("journal.jsonl")).await.unwrap())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_does_what_a_journal_promises() {
    harness_testing::check_journal(|| Store(tempfile::tempdir().unwrap())).await;
}
