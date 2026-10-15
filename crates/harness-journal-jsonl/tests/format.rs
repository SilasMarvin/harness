//! A journal's records load and save back byte for byte: every durable event, with and without
//! its optional fields, an event with an unknown tag, and a message holding an unknown block. One
//! reply has its model call journaled and the other, as in a journal written before model calls
//! were journaled, does not.

use futures::TryStreamExt;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Record;
use harness_journal_jsonl::JsonlJournal;

const FIXTURE: &str = include_str!("fixtures/journal.jsonl");

#[test]
fn every_record_saves_back_byte_for_byte() {
    let mut tags = Vec::new();
    for line in FIXTURE.lines() {
        let record: Record = serde_json::from_str(line).unwrap();
        assert_eq!(serde_json::to_string(&record).unwrap(), line);
        assert!(record.event.durable(), "{line}");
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
        ]
    );
}

#[tokio::test]
async fn the_journal_loads_every_record_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    std::fs::write(&path, FIXTURE).unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();

    let agents: Vec<_> = journal.agents().try_collect().await.unwrap();
    let mut records: Vec<Record> = Vec::new();
    for agent in agents {
        records.extend(journal.load(agent).try_collect::<Vec<_>>().await.unwrap());
    }
    records.sort_by_key(|r| r.seq);
    let saved: Vec<String> = records.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    assert_eq!(saved, FIXTURE.lines().collect::<Vec<_>>());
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
        }
    );
}
