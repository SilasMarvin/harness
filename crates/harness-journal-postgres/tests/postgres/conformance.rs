//! The journal does what core's `Journal` promises.

use std::sync::Arc;

use harness_journal_postgres::PostgresJournal;
use harness_testing::JournalStore;

use crate::support::Db;

/// Makes its schema when the first journal opens, since a store is made outside async code.
struct Store(Db);

#[async_trait::async_trait]
impl JournalStore for Store {
    type Journal = PostgresJournal;
    async fn open(&self) -> Arc<PostgresJournal> {
        self.0.schema.setup(&self.0.admin).await.unwrap();
        Arc::new(self.0.journal().await)
    }
    fn shared(&self) -> bool {
        true
    }
    fn resume_takes_over(&self) -> bool {
        true
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: mise run postgres"]
async fn it_does_what_a_journal_promises() {
    harness_testing::check_journal(|| Store(Db::empty())).await;
}
