//! An agent whose journal write failed goes on from its journal once the journal works again.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Provider;
use harness_core::text_content;
use harness_journal_sqlite::SqliteJournal;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

const GUARD: Duration = Duration::from_secs(20);

async fn open(path: &Path) -> Arc<SqliteJournal> {
    let journal = SqliteJournal::open(path, Duration::from_millis(20), Duration::from_millis(50));
    Arc::new(journal.await.unwrap())
}

fn chat(provider: Arc<dyn Provider>) -> Agent {
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::MIN,
    };
    Agent::new(provider, Arc::new(Service::new(Arc::new(Chat::new(turns)))))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_a_busy_database_failed_can_be_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let harness = Harness::builder(open(&path).await).build();
    let steps = [Step::text("one"), Step::text("two")];
    let handle =
        harness.spawn(chat(Arc::new(ScriptedProvider::new(steps)))).execute().await.unwrap();
    let me = harness.endpoint();
    me.request(handle.id(), text_content("first"), GUARD).await.unwrap();

    // Another program holds the write lock for longer than the busy timeout.
    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    me.request(handle.id(), text_content("second"), GUARD).await.unwrap_err();
    let failed = tokio::time::timeout(GUARD, handle.join()).await.unwrap();
    assert!(matches!(failed, Err(Error::Journal(_))), "{failed:?}");
    other.execute_batch("ROLLBACK").unwrap();

    let again = chat(Arc::new(ScriptedProvider::new([Step::text("three")])));
    let resumed = harness.resume(handle.id(), again).execute().await;
    let resumed = resumed.map(|handle| handle.id());
    harness.shutdown().await;
    assert_eq!(resumed.unwrap(), handle.id());
}
