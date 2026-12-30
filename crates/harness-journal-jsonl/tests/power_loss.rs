//! What a power loss leaves of the journal. `mise run power-loss` runs this.

use harness_journal_jsonl::JsonlJournal;
use harness_testing::check_power_loss;

#[tokio::test]
#[ignore = "needs strace"]
async fn a_power_loss_takes_nothing_acknowledged() {
    // In a directory the journal makes.
    check_power_loss("a_power_loss_takes_nothing_acknowledged", |dir| {
        JsonlJournal::open(dir.join("new/journal"))
    })
    .await;
}
