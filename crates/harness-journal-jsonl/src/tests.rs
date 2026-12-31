//! Appends whose write, sync or rollback fails.

use futures::TryStreamExt;
use harness_core::event::Custom;
use serde_json::json;

use super::*;
use crate::storage::Faults;
use crate::storage::SYNCED_DIRS;

fn note(agent: AgentId, text: &str) -> Arc<Event> {
    let (kind, data) = ("note".into(), json!(text));
    Arc::new(Event::from(Custom { agent, kind, data, durable: true }))
}

async fn texts(journal: &JsonlJournal, agent: AgentId) -> Vec<String> {
    let records: Vec<Record> = journal.load(agent).try_collect().await.unwrap();
    let text = |record: &Record| match &*record.event {
        Event::Custom(custom) => custom.data.as_str().unwrap().to_string(),
        other => panic!("{other:?}"),
    };
    records.iter().map(text).collect()
}

/// A journal holding `["kept"]`, whose next append hits `faults`.
async fn faulty(path: &Path, agent: AgentId, faults: Faults) -> JsonlJournal {
    let journal = JsonlJournal::open(path).await.unwrap();
    journal.append(&[note(agent, "kept")]).await.unwrap();
    *journal.state.lock().await.storage.faults.lock().unwrap() = faults;
    journal
}

#[tokio::test]
async fn a_failed_append_keeps_nothing_and_the_next_one_succeeds() {
    let cases = [
        Faults { short_write: Some(0), ..Faults::default() },
        Faults { short_write: Some(150), ..Faults::default() },
        // The second sync is the rollback's.
        Faults { syncs: 1, ..Faults::default() },
    ];
    for faults in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        let agent = AgentId::new();
        let journal = faulty(&path, agent, faults).await;
        let before = std::fs::read(&path).unwrap();
        let lost = [note(agent, "lost 1"), note(agent, "lost 2")];
        let error = journal.append(&lost).await.unwrap_err().to_string();
        assert!(error.contains("nothing was appended"), "got: {error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(texts(&journal, agent).await, ["kept"]);

        journal.append(&[note(agent, "next")]).await.unwrap();
        assert_eq!(texts(&journal, agent).await, ["kept", "next"]);
        drop(journal);
        let journal = JsonlJournal::open(&path).await.unwrap();
        assert_eq!(texts(&journal, agent).await, ["kept", "next"]);
    }
}

#[tokio::test]
async fn a_failed_rollback_is_reported_and_retried_before_the_next_write() {
    let cases = [
        Faults { syncs: 1, truncations: 2, ..Faults::default() },
        Faults { syncs: 3, ..Faults::default() },
        Faults { short_write: Some(400), truncations: 2, ..Faults::default() },
    ];
    for faults in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        let agent = AgentId::new();
        let journal = faulty(&path, agent, faults).await;
        let long = "x".repeat(200);
        let lost = [note(agent, &long), note(agent, &long)];
        let error = journal.append(&lost).await.unwrap_err().to_string();
        assert!(error.contains("may find its events"), "got: {error}");
        assert_eq!(texts(&journal, agent).await, ["kept"]);

        let error = journal.append(&[note(agent, "a")]).await.unwrap_err().to_string();
        assert!(error.contains("nothing was appended"), "the retried cut fails too: {error}");
        journal.append(&[note(agent, "b")]).await.unwrap();
        assert_eq!(texts(&journal, agent).await, ["kept", "b"]);
        drop(journal);
        let journal = JsonlJournal::open(&path).await.unwrap();
        assert_eq!(texts(&journal, agent).await, ["kept", "b"]);
    }
}

#[test]
fn pages_cover_every_line_once_in_order() {
    let line = |len| Line { seq: 0, offset: 0, len };
    let mut lines = vec![line(1); 200];
    lines.splice(70..70, [line(5 << 20), line(700_000), line(700_000)]);
    let sizes: Vec<usize> = pages(&lines).map(<[Line]>::len).collect();
    assert_eq!(sizes.iter().sum::<usize>(), lines.len());
    assert!(sizes.iter().all(|size| (1..=64).contains(size)), "{sizes:?}");
    assert!(pages(&[]).next().is_none());
}

#[tokio::test]
async fn dropping_the_journal_unlocks_a_file_another_handle_still_shares() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let journal = JsonlJournal::open(&path).await.unwrap();
    // As a process spawned at this moment holds until it starts its program.
    let _shared = journal.state.lock().await.storage.file().try_clone().unwrap();
    drop(journal);
    JsonlJournal::open(&path).await.unwrap();
}

#[tokio::test]
async fn dropping_the_journal_unlocks_a_file_whose_state_is_still_owned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let journal = JsonlJournal::open(&path).await.unwrap();
    // As a finished append does between releasing the state and letting go of it.
    let _owned = journal.state.clone();
    drop(journal);
    JsonlJournal::open(&path).await.unwrap();
}

#[test]
fn opening_an_empty_file_syncs_the_directories_an_earlier_open_may_have_created() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let path = root.join("a/b/j");
    let synced = |expected: bool| {
        SYNCED_DIRS.take();
        drop(Storage::open(&path).unwrap().unwrap());
        let dirs = SYNCED_DIRS.take();
        for dir in ["a/b", "a", ""] {
            assert_eq!(dirs.contains(&root.join(dir)), expected, "{dir:?} in {dirs:?}");
        }
    };
    // What an open that stopped before its syncs leaves.
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    synced(true);
    synced(true);
    std::fs::write(&path, "{}\n").unwrap();
    synced(false);
}
