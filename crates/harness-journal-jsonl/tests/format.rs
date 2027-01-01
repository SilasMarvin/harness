//! A journal's records load and save back byte for byte: every durable event, with and without
//! its optional fields, an event with an unknown tag, and a message holding an unknown block. One
//! reply has its model call journaled and the other, as in a journal written before model calls
//! were journaled, does not. A journal written before model calls, interrupts and lifetimes were
//! journaled (`journal-v0.jsonl`) loads, saves back and replays too. One written before a tool
//! result said why its call failed (`journal-before-error-kind.jsonl`) replays too.

use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Record;
use harness_journal_jsonl::JsonlJournal;

const FIXTURE: &str = include_str!("fixtures/journal.jsonl");
const V0: &str = include_str!("fixtures/journal-v0.jsonl");

const BEFORE_ERROR_KIND: &str = include_str!("fixtures/journal-before-error-kind.jsonl");

const REVIEWER: &str = "0199c4a0-0000-7000-8000-000000000002";
const INTERRUPTED: &str = "0199c4a0-0000-7000-8000-000000000003";

#[test]
fn every_record_saves_back_byte_for_byte() {
    let mut tags = Vec::new();
    for line in FIXTURE.lines() {
        let record: Record = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&record).unwrap(), line);
        assert!(record.event.is_durable(), "{line}");
        assert_eq!(matches!(*record.event, Event::Unknown(_)), record.event.tag() == "plugin_note");
        tags.push(record.event.tag().to_string());
    }
    assert_eq!(
        tags,
        [
            "agent_spawned",
            "agent_spawned",
            "message_appended",
            "message_appended",
            "model_call_completed",
            "message_appended",
            "message_appended",
            "message_appended",
            "context_checkpoint",
            "context_checkpoint",
            "custom",
            "plugin_note",
            "agent_finished",
            "agent_finished",
            "agent_finished",
            "agent_spawned",
            "message_appended",
            "message_appended",
            "message_appended",
            "interrupted",
            "interrupted",
            "context_checkpoint",
            "agent_finished",
        ]
    );
}

/// Every record of the journal `fixture` holds, loaded through a [`JsonlJournal`], in sequence
/// order.
async fn load(fixture: &str) -> Vec<Record> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    std::fs::write(&path, fixture).unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let agents: Vec<_> = journal.agents().try_collect().await.unwrap();
    let mut records: Vec<Record> = Vec::new();
    for agent in agents {
        records.extend(journal.load(agent).try_collect::<Vec<_>>().await.unwrap());
    }
    records.sort_by_key(|r| r.seq);
    records
}

fn saved(records: &[Record]) -> Vec<String> {
    records.iter().map(|r| serde_json::to_string(r).unwrap()).collect()
}

/// The texts of the history `agent`'s records replay to.
fn replayed(records: &[Record], agent: &str) -> Vec<String> {
    let agent: AgentId = agent.parse().unwrap();
    let records = records.iter().filter(|r| r.event.agent() == Some(agent));
    let records =
        records.map(|r| Record { seq: r.seq, ts_millis: r.ts_millis, event: r.event.clone() });
    harness_core::history(records).unwrap().iter().map(|m| m.text()).collect()
}

#[tokio::test]
async fn the_journal_loads_every_record_unchanged() {
    let records = load(FIXTURE).await;
    assert_eq!(saved(&records), FIXTURE.lines().collect::<Vec<_>>());
    assert_eq!(replayed(&records, INTERRUPTED), ["go", "part", "shorter"]);
}

#[tokio::test]
async fn a_journal_written_before_model_calls_and_interrupts_loads_and_replays() {
    let records = load(V0).await;
    assert_eq!(saved(&records), V0.lines().collect::<Vec<_>>());
    assert_eq!(replayed(&records, REVIEWER), ["hello", "ok"]);
    let used = harness_core::usage(records);
    assert_eq!(used.model_calls, 2, "each reply counts as a model call");
    assert_eq!(used.tokens.total(), 37);
}

#[tokio::test]
async fn tool_results_journaled_before_error_kinds_have_none() {
    let records = load(BEFORE_ERROR_KIND).await;
    let history = harness_core::history(records).unwrap();
    let results = history.iter().flat_map(|m| &m.content).filter_map(|b| b.as_tool_result());
    let results: Vec<_> = results
        .map(|r| {
            let text = harness_core::render_text(&r.content);
            let start = text.split(':').next().unwrap().to_string();
            (start, r.is_error, r.error_kind.clone())
        })
        .collect();
    let read = |text: &str| (text.to_string(), true, None);
    assert_eq!(
        results,
        ["unknown tool", "invalid arguments", "unknown outcome", "cancelled"].map(read)
    );
}

#[test]
fn usage_counts_each_reply_once_with_or_without_its_model_call() {
    let records = FIXTURE.lines().map(|line| serde_json::from_str::<Record>(line).unwrap());
    let used = harness_core::usage(records);
    assert_eq!(used.model_calls, 2);
    assert_eq!(
        used.tokens,
        harness_core::Usage {
            input_tokens: 10,
            output_tokens: 20,
            cache_read_input_tokens: 3,
            cache_creation_input_tokens: 4,
            cache_creation_1h_input_tokens: 0,
        }
    );
}
