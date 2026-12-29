//! Opening a journal cut short at every byte offset recovers exactly its complete lines.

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
    }))
}

fn finished(agent: AgentId, error: Option<&str>) -> Arc<Event> {
    Arc::new(Event::from(AgentFinished {
        agent,
        message: None,
        error: error.map(Into::into),
        cancel_cause: None,
    }))
}

/// Batches of events for three agents, appended one batch per `append` call.
fn batches([a, b, c]: [AgentId; 3]) -> Vec<Vec<Arc<Event>>> {
    let tool_use = ToolUse { id: "t1".into(), name: "read".into(), input: json!({"path": "ä"}) };
    let tool_result = ToolResult { id: "t1".into(), content: Vec::new(), is_error: false };
    vec![
        vec![spawned(a, Lineage::root())],
        vec![spawned(b, Lineage::root().child(a)), appended(a, Message::user("héllo — 日本語 🦀"))],
        vec![
            appended(b, Message { role: Role::Assistant, content: vec![Block::ToolUse(tool_use)] }),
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

/// A complete journal file and the events it holds, one per line.
struct Written {
    agents: [AgentId; 3],
    events: Vec<Arc<Event>>,
    bytes: Vec<u8>,
    /// Offset just past each line's newline.
    line_ends: Vec<usize>,
}

/// Writes the first `cut` bytes of `written` to `path`, opens it, and checks that the journal holds
/// exactly the complete lines and that a further append is numbered after them and survives a
/// reopen.
async fn check_prefix(written: &Written, path: &Path, cut: usize) {
    let Written { agents, events, bytes, line_ends } = written;
    std::fs::write(path, &bytes[..cut]).unwrap();
    let complete = line_ends.iter().take_while(|end| **end <= cut).count();
    let complete_len = if complete == 0 { 0 } else { line_ends[complete - 1] };

    let journal = JsonlJournal::open(path).await.unwrap_or_else(|e| panic!("cut {cut}: {e}"));
    assert_eq!(std::fs::metadata(path).unwrap().len(), complete_len as u64, "cut {cut}");

    let reference = Arc::new(MemoryJournal::new());
    reference.append(&events[..complete]).await.unwrap();
    let mut seqs = Vec::new();
    for &agent in agents {
        let loaded = load(&journal, agent).await;
        let expected = events_of(&load(reference.as_ref(), agent).await);
        assert_eq!(events_of(&loaded), expected, "cut {cut}: agent {agent}");
        seqs.extend(loaded.iter().map(|r| r.seq));
    }
    seqs.sort();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "cut {cut}: {seqs:?}");

    let probe = finished(agents[2], Some("probe"));
    journal.append(std::slice::from_ref(&probe)).await.unwrap();
    drop(journal);
    let reopened = JsonlJournal::open(path).await.unwrap_or_else(|e| panic!("cut {cut}: {e}"));
    reference.append(&[probe]).await.unwrap();
    let loaded = load(&reopened, agents[2]).await;
    let probe_seq = loaded.last().unwrap().seq;
    assert!(seqs.iter().all(|seq| *seq < probe_seq), "cut {cut}: {probe_seq} after {seqs:?}");
    let expected = events_of(&load(reference.as_ref(), agents[2]).await);
    assert_eq!(events_of(&loaded), expected, "cut {cut}");
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_every_prefix_recovers_exactly_its_complete_lines() {
    let dir = tempfile::tempdir().unwrap();
    let agents = [AgentId::new(), AgentId::new(), AgentId::new()];
    let batches = batches(agents);

    let full_path = dir.path().join("full.jsonl");
    {
        let journal = JsonlJournal::open(&full_path).await.unwrap();
        for batch in &batches {
            journal.append(batch).await.unwrap();
        }
    }
    let bytes = std::fs::read(&full_path).unwrap();
    let line_ends: Vec<usize> =
        bytes.iter().enumerate().filter(|(_, b)| **b == b'\n').map(|(i, _)| i + 1).collect();
    let events: Vec<_> = batches.into_iter().flatten().collect();
    assert_eq!(line_ends.len(), events.len());
    assert_eq!(line_ends.last(), Some(&bytes.len()));
    let written = Written { agents, events, bytes, line_ends };

    // Each check waits on `fsync`, so checks run concurrently, each on its own file.
    futures::stream::iter(0..=written.bytes.len())
        .for_each_concurrent(32, |cut| {
            let path = dir.path().join(format!("{cut}.jsonl"));
            let written = &written;
            async move { check_prefix(written, &path, cut).await }
        })
        .await;
}
