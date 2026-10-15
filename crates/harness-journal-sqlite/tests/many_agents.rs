//! How many agents a SQLite journal runs at once does not depend on the open-file limit. The test
//! lowers the limit for its whole process, so it has a binary of its own.
#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Session;
use harness_journal_sqlite::SqliteJournal;
use harness_testing::ScriptedProvider;

struct WaitForClose;

#[async_trait]
impl Policy for WaitForClose {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "WaitForClose".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>, Error> {
        match session.recv().await {
            Ok(_) | Err(Error::Closed) => {}
            Err(e) => return Err(e),
        }
        Ok(Arc::new(Message::assistant("done")))
    }
}

/// Lowers this process's soft limit on open files to `limit`.
fn limit_open_files(limit: u64) {
    let mut current = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) }, 0);
    let lowered =
        libc::rlimit { rlim_cur: limit.min(current.rlim_max), rlim_max: current.rlim_max };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thousand_agents_run_under_a_low_open_file_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let journal = SqliteJournal::open(path, Duration::from_millis(10), Duration::from_secs(5));
    let journal = Arc::new(journal.await.unwrap());
    let harness = Harness::builder(journal).build();
    limit_open_files(64);

    let agent = || Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(WaitForClose));
    let mut running = Vec::new();
    for _ in 0..1000 {
        running.push(harness.spawn(agent()).execute().await.unwrap());
    }
    let main = harness.endpoint();
    for handle in &mut running {
        main.close_inbox(handle.id()).unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "done");
    }
    harness.shutdown().await;
}
