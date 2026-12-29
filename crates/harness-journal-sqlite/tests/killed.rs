//! A process killed while appending loses nothing it was told is durable, and leaves no append half
//! done and no lock behind.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Record;
use harness_core::event::Custom;
use harness_journal_sqlite::SqliteJournal;

const PATH: &str = "HARNESS_KILLED_JOURNAL";
const AGENT: &str = "HARNESS_KILLED_AGENT";
/// Records in each append.
const BATCH: usize = 3;

async fn open(path: &Path) -> SqliteJournal {
    SqliteJournal::open(path, Duration::from_secs(1), Duration::from_secs(5)).await.unwrap()
}

/// Appends until killed, printing a line after each append returns. Runs in the child process.
#[tokio::test]
async fn child_appends_until_killed() {
    let Some(path) = std::env::var_os(PATH) else { return };
    let agent: AgentId = std::env::var(AGENT).unwrap().parse().unwrap();
    let journal = open(Path::new(&path)).await;
    loop {
        let note = || {
            let (kind, data) = ("note".to_string(), serde_json::json!("x".repeat(5000)));
            Arc::new(Event::from(Custom { agent, kind, data, durable: true }))
        };
        journal.append(&[note(), note(), note()]).await.unwrap();
        let mut out = std::io::stdout();
        writeln!(out, "appended").and_then(|()| out.flush()).unwrap();
    }
}

#[tokio::test]
async fn a_killed_process_leaves_every_acknowledged_append_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let mut acknowledged = 0;
    for appends in [1, 2, 5, 9, 14] {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_appends_until_killed", "--nocapture"])
            .env(PATH, &path)
            .env(AGENT, agent.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines().map(Result::unwrap);
        let told = lines.filter(|line| line.ends_with("appended")).take(appends).count();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(told, appends);
        acknowledged += appends;

        let journal = open(&path).await;
        let records: Vec<Record> = journal.load(agent).try_collect().await.unwrap();
        assert_eq!(records.len() % BATCH, 0, "an append is kept whole or not at all");
        assert!(records.len() / BATCH >= acknowledged, "acknowledged appends are kept");
        acknowledged = records.len() / BATCH;
    }
}
