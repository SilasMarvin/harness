//! What a power loss leaves of the journal. `mise run power-loss` runs this.

use std::time::Duration;

use harness_journal_sqlite::SqliteJournal;
use harness_testing::check_power_loss;

#[tokio::test]
#[ignore = "needs strace"]
async fn a_power_loss_takes_nothing_acknowledged() {
    check_power_loss("a_power_loss_takes_nothing_acknowledged", |dir| {
        SqliteJournal::open(dir.join("journal"), Duration::from_secs(1), Duration::from_secs(5))
    })
    .await;
}
