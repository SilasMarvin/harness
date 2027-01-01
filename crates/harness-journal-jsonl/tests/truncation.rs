//! Opening a journal cut short at every byte offset, or with a hole in its last append, recovers
//! exactly its complete appends.

use std::path::Path;
use std::sync::Arc;

use futures::StreamExt;
use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Record;
use harness_core::Role;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::Custom;
use harness_core::event::MessageAppended;
use harness_journal_jsonl::JsonlJournal;
use harness_testing::MemoryJournal;
use serde_json::Value;
use serde_json::json;

fn spawned(agent: AgentId, lineage: Lineage) -> Arc<Event> {
    Arc::new(Event::from(AgentSpawned {
        agent,
        lineage,
        policy: "p".into(),
        name: None,
        resumed: false,
        after: None,
        tool_use: None,
        lifetime: None,
    }))
}

fn appended(agent: AgentId, message: Message) -> Arc<Event> {
    Arc::new(Event::from(MessageAppended {
        agent,
        message: Arc::new(message),
        usage: None,
        stop: None,
        counted: false,
    }))
}

fn finished(agent: AgentId, error: Option<&str>) -> Arc<Event> {
    Arc::new(Event::from(AgentFinished {
        agent,
        message: None,
        error: error.map(Into::into),
        error_kind: None,
        cancel_cause: None,
    }))
}

/// Batches of events for three agents, appended one batch per `append` call.
fn batches([a, b, c]: [AgentId; 3]) -> Vec<Vec<Arc<Event>>> {
    let tool_use = ToolUse { id: "t1".into(), name: "read".into(), input: json!({"path": "ä"}) };
    let tool_result =
        ToolResult { id: "t1".into(), content: Vec::new(), is_error: false, error_kind: None };
    vec![
        vec![spawned(a, Lineage::root())],
        vec![spawned(b, Lineage::root().child(a)), appended(a, Message::user("héllo — 日本語 🦀"))],
        vec![
            appended(b, Message::new(Role::Assistant, vec![Block::ToolUse(tool_use)])),
            appended(b, Message::tool_results(vec![tool_result])),
        ],
        vec![Arc::new(Event::from(Custom {
            agent: c,
            kind: "test.note".into(),
            data: json!({"ok": "✓"}),
            durable: true,
        }))],
        vec![finished(b, Some("boom"))],
        vec![appended(a, Message::assistant("done ✅")), finished(a, None)],
    ]
}

async fn load(journal: &dyn Journal, agent: AgentId) -> Vec<Record> {
    journal.load(agent).try_collect().await.unwrap()
}

/// Each record's event as JSON, leaving out the sequence number and timestamp, which differ
/// between journals.
fn events_of(records: &[Record]) -> Vec<Value> {
    records.iter().map(|r| serde_json::to_value(&r.event).unwrap()).collect()
}

/// A complete journal file and the appends that wrote it.
struct Written {
    agents: [AgentId; 3],
    batches: Vec<Vec<Arc<Event>>>,
    bytes: Vec<u8>,
    /// Offset just past each append's last newline.
    ends: Vec<usize>,
}

async fn write_all(path: &Path) -> Written {
    let agents = [AgentId::new(), AgentId::new(), AgentId::new()];
    let batches = batches(agents);
    let journal = JsonlJournal::open(path).await.unwrap();
    let mut ends = Vec::new();
    for batch in &batches {
        journal.append(batch).await.unwrap();
        ends.push(std::fs::metadata(path).unwrap().len() as usize);
    }
    Written { agents, batches, bytes: std::fs::read(path).unwrap(), ends }
}

/// Opens a journal file of `bytes` and checks that opening leaves the file alone, that the
/// journal holds exactly the first `kept` appends, and that a further append is numbered after
/// them, leaves nothing else in the file, and survives a reopen.
async fn check(written: &Written, path: &Path, bytes: &[u8], kept: usize, case: &str) {
    let Written { agents, batches, ends, .. } = written;
    std::fs::write(path, bytes).unwrap();
    let journal = JsonlJournal::open(path).await.unwrap_or_else(|e| panic!("{case}: {e}"));
    assert_eq!(std::fs::read(path).unwrap(), bytes, "{case}: opening changed the file");

    let reference = Arc::new(MemoryJournal::new());
    for batch in &batches[..kept] {
        reference.append(batch).await.unwrap();
    }
    let mut seqs = Vec::new();
    for &agent in agents {
        let loaded = load(&journal, agent).await;
        let expected = events_of(&load(reference.as_ref(), agent).await);
        assert_eq!(events_of(&loaded), expected, "{case}: agent {agent}");
        seqs.extend(loaded.iter().map(|r| r.seq));
    }

    let probe = finished(agents[2], Some("probe"));
    journal.append(std::slice::from_ref(&probe)).await.unwrap();
    drop(journal);
    let file = std::fs::read(path).unwrap();
    let kept_len = if kept == 0 { 0 } else { ends[kept - 1] };
    assert_eq!(file[..kept_len], written.bytes[..kept_len], "{case}: acknowledged bytes changed");
    assert_eq!(file[kept_len..].iter().filter(|b| **b == b'\n').count(), 1, "{case}");

    let reopened = JsonlJournal::open(path).await.unwrap_or_else(|e| panic!("{case}: {e}"));
    reference.append(&[probe]).await.unwrap();
    let loaded = load(&reopened, agents[2]).await;
    let probe_seq = loaded.last().unwrap().seq;
    assert!(seqs.iter().all(|seq| *seq < probe_seq), "{case}: {probe_seq} after {seqs:?}");
    let expected = events_of(&load(reference.as_ref(), agents[2]).await);
    assert_eq!(events_of(&loaded), expected, "{case}");
}

// Each check waits on `fsync`, so checks run concurrently, each on its own file.
const CONCURRENT: usize = 32;

#[tokio::test(flavor = "multi_thread")]
async fn opening_every_prefix_recovers_exactly_its_complete_appends() {
    let dir = tempfile::tempdir().unwrap();
    let written = write_all(&dir.path().join("full")).await;
    futures::stream::iter(0..=written.bytes.len())
        .for_each_concurrent(CONCURRENT, |cut| {
            let path = dir.path().join(cut.to_string());
            let written = &written;
            async move {
                // An append is whole once its last record is, with or without the newline.
                let kept = written.ends.iter().filter(|end| **end - 1 <= cut).count();
                check(written, &path, &written.bytes[..cut], kept, &format!("cut {cut}")).await;
                std::fs::remove_file(path).unwrap();
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hole_anywhere_in_the_last_append_costs_only_that_append() {
    let dir = tempfile::tempdir().unwrap();
    let written = write_all(&dir.path().join("full")).await;
    let end = written.bytes.len();
    let kept = written.ends.len() - 1;
    let start = written.ends[kept - 1];
    let step = 23;
    let holes = (start..end)
        .step_by(step)
        .flat_map(|from| (from + 1..end).step_by(step).chain([end]).map(move |to| (from, to)));
    futures::stream::iter(holes)
        .for_each_concurrent(CONCURRENT, |(from, to)| {
            let path = dir.path().join(format!("{from}-{to}"));
            let written = &written;
            async move {
                let mut bytes = written.bytes.clone();
                bytes[from..to].fill(0);
                check(written, &path, &bytes, kept, &format!("hole {from}..{to}")).await;
                std::fs::remove_file(path).unwrap();
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn damage_before_the_last_append_fails_the_open_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let written = write_all(&dir.path().join("full")).await;
    let acknowledged = written.ends[written.ends.len() - 2];
    for offset in (0..acknowledged).step_by(7) {
        for damage in [0, b'\n', b'}'] {
            let mut bytes = written.bytes.clone();
            if bytes[offset] == damage {
                continue;
            }
            bytes[offset] = damage;
            let path = dir.path().join("damaged");
            std::fs::write(&path, &bytes).unwrap();
            // A `}` inside a string leaves a line that is still a record.
            if let Err(e) = JsonlJournal::open(&path).await {
                assert!(e.to_string().contains("line "), "got: {e}");
            } else {
                assert_eq!(damage, b'}', "offset {offset}: damage {damage} was not noticed");
            }
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "offset {offset}");
        }
    }
}
