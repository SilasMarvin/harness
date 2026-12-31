use std::io::Seek;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Record;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::Custom;
use harness_core::event::MessageAppended;
use harness_core::event::TextDelta;
use harness_journal_jsonl::JsonlJournal;
use harness_testing::transcript;

fn message(agent: AgentId, text: &str) -> Arc<Event> {
    Arc::new(Event::from(MessageAppended {
        agent,
        message: Arc::new(Message::user(text)),
        usage: None,
        stop: None,
        counted: false,
    }))
}

fn finished(agent: AgentId) -> Arc<Event> {
    Arc::new(Event::from(AgentFinished {
        agent,
        message: None,
        error: None,
        error_kind: None,
        cancel_cause: None,
    }))
}

async fn load(journal: &JsonlJournal, agent: AgentId) -> Result<Vec<Record>, Error> {
    journal.load(agent).try_collect().await
}

fn append_raw(path: &Path, text: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

#[tokio::test]
async fn journal_round_trips_known_events_and_falls_back_for_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/journal.jsonl");
    let agent = AgentId::new();
    {
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal.append(&[message(agent, "hi"), finished(agent)]).await.unwrap();
    }
    append_raw(
        &path,
        &format!(
            "{{\"seq\":2,\"ts_millis\":300,\"event\":{{\"event\":\"custom_plugin_event\",\"agent\":\"{agent}\",\"data\":{{\"x\":42}}}}}}\n"
        ),
    );

    let journal = JsonlJournal::open(&path).await.unwrap();
    let loaded = load(&journal, agent).await.unwrap();
    assert_eq!(loaded.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![0, 1, 2]);
    assert!(matches!(*loaded[0].event, Event::MessageAppended(_)));
    assert!(matches!(*loaded[1].event, Event::AgentFinished(_)));
    let Event::Unknown(unknown) = &*loaded[2].event else { panic!("{:?}", loaded[2].event) };
    assert_eq!(unknown.tag(), "custom_plugin_event");
    assert_eq!(unknown.data()["data"]["x"], 42);
    let original: serde_json::Value =
        serde_json::from_str(std::fs::read_to_string(&path).unwrap().lines().nth(2).unwrap())
            .unwrap();

    // Re-saving the unknown event into another journal writes the same event.
    let copy_path = dir.path().join("copy.jsonl");
    {
        let copy = JsonlJournal::open(&copy_path).await.unwrap();
        copy.append(std::slice::from_ref(&loaded[2].event)).await.unwrap();
    }
    let copied: serde_json::Value =
        serde_json::from_str(std::fs::read_to_string(&copy_path).unwrap().trim_end()).unwrap();
    assert_eq!(copied["event"], original["event"]);

    let history = transcript(loaded);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].role, harness_core::Role::User);
}

#[tokio::test]
async fn reopening_continues_sequence_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let agent = AgentId::new();
    {
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal.append(&[message(agent, "a"), message(agent, "b")]).await.unwrap();
        journal.append(&[message(agent, "c")]).await.unwrap();
    }
    let journal = JsonlJournal::open(&path).await.unwrap();
    journal.append(&[finished(agent)]).await.unwrap();

    let seqs: Vec<u64> = load(&journal, agent).await.unwrap().iter().map(|r| r.seq).collect();
    assert_eq!(seqs, vec![0, 1, 2, 3]);
}

#[tokio::test]
async fn a_torn_final_line_is_ignored_and_removed_by_the_next_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let agent = AgentId::new();
    {
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal.append(&[message(agent, "kept")]).await.unwrap();
    }
    let intact = std::fs::read(&path).unwrap();
    append_raw(&path, &format!("{{\"seq\":1,\"ts_millis\":1,\"agent\":\"{agent}\",\"eve"));
    let torn = std::fs::read(&path).unwrap();

    let journal = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), torn, "opening changes nothing");
    journal.append(&[finished(agent)]).await.unwrap();
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.as_bytes().starts_with(&intact) && file.lines().count() == 2, "{file}");

    let loaded = load(&journal, agent).await.unwrap();
    assert_eq!(loaded.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![0, 1]);
    assert_eq!(transcript(loaded)[0].text(), "kept");
}

#[tokio::test]
async fn a_malformed_record_with_a_known_tag_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let agent = AgentId::new();
    {
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal.append(&[message(agent, "fine")]).await.unwrap();
    }
    append_raw(
        &path,
        &format!(
            "{{\"seq\":1,\"ts_millis\":1,\"agent\":\"{agent}\",\"event\":{{\"event\":\"message_appended\",\"agent\":\"{agent}\"}}}}\n"
        ),
    );

    let journal = JsonlJournal::open(&path).await.unwrap();
    let err = load(&journal, agent).await.unwrap_err();
    assert!(matches!(&err, Error::Journal(m) if m.contains("message_appended")), "got: {err:?}");
}

#[tokio::test]
async fn a_line_that_is_not_a_record_fails_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    std::fs::write(&path, "not json\n").unwrap();
    let err = JsonlJournal::open(&path).await.err().unwrap();
    assert!(matches!(&err, Error::Journal(m) if m.contains("line 1")), "got: {err:?}");
}

#[tokio::test]
async fn load_returns_only_that_agents_records_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let (a, b) = (AgentId::new(), AgentId::new());
    let journal = JsonlJournal::open(&path).await.unwrap();
    journal
        .append(&[Arc::new(Event::from(AgentSpawned {
            agent: a,
            lineage: Lineage::root(),
            policy: "p".into(),
            name: None,
            resumed: false,
            after: None,
            tool_use: None,
            lifetime: None,
        }))])
        .await
        .unwrap();
    journal.append(&[message(b, "b1"), message(a, "a1")]).await.unwrap();
    journal.append(&[message(b, "b2")]).await.unwrap();
    journal.append(&[message(a, "a2"), finished(a)]).await.unwrap();

    let records = load(&journal, a).await.unwrap();
    assert!(records.iter().all(|r| r.event.agent() == Some(a)));
    assert_eq!(records.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![0, 2, 4, 5]);
    let texts: Vec<String> = transcript(records).iter().map(|m| m.text()).collect();
    assert_eq!(texts, vec!["a1", "a2"]);

    let texts: Vec<String> =
        transcript(load(&journal, b).await.unwrap()).iter().map(|m| m.text()).collect();
    assert_eq!(texts, vec!["b1", "b2"]);
    assert!(load(&journal, AgentId::new()).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_appends_midway_leaves_file_and_index_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let agent = AgentId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    // Larger than tokio's per-write buffer, so each append spans several awaits.
    let big = "x".repeat(3 << 20);
    let mut dropped = 0;
    for i in 0..16 {
        let events = [message(agent, &big)];
        if tokio::time::timeout(Duration::from_micros(250 * i), journal.append(&events))
            .await
            .is_err()
        {
            dropped += 1;
        }
    }
    assert!(dropped > 0, "no append was dropped; the test did not exercise cancellation");
    journal.append(&[finished(agent)]).await.unwrap();

    let loaded = load(&journal, agent).await.unwrap();
    assert!(matches!(*loaded.last().unwrap().event, Event::AgentFinished(_)));
    drop(journal);

    let reopened = JsonlJournal::open(&path).await.unwrap();
    let reloaded = load(&reopened, agent).await.unwrap();
    let seqs: Vec<u64> = reloaded.iter().map(|r| r.seq).collect();
    assert_eq!(seqs, loaded.iter().map(|r| r.seq).collect::<Vec<_>>());
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
}

#[tokio::test]
async fn a_journal_file_opens_once_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let journal = JsonlJournal::open(&path).await.unwrap();
    let err = JsonlJournal::open(&path).await.err().unwrap();
    assert!(err.to_string().contains("still open"), "got: {err}");
    drop(journal);
    JsonlJournal::open(&path).await.unwrap();
}

#[tokio::test]
async fn agents_lists_each_agent_once_in_order_of_its_first_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let (a, b) = (AgentId::new(), AgentId::new());
    {
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal.append(&[message(b, "1"), message(a, "2"), message(b, "3")]).await.unwrap();
    }
    let journal = JsonlJournal::open(&path).await.unwrap();
    let agents: Vec<AgentId> = journal.agents().try_collect().await.unwrap();
    assert_eq!(agents, [b, a]);
}

#[tokio::test]
async fn an_unfinished_stream_does_not_keep_the_journal_locked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let journal = JsonlJournal::open(&path).await.unwrap();
    let agent = AgentId::new();
    journal.append(&[message(agent, "1")]).await.unwrap();
    let pending = journal.load(agent);
    drop(journal);
    JsonlJournal::open(&path).await.unwrap();
    let err = pending.try_collect::<Vec<_>>().await.err().unwrap();
    assert!(err.to_string().contains("journal closed"), "got: {err}");
}

#[tokio::test]
async fn append_refuses_events_that_are_not_durable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let agent = AgentId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let delta = Arc::new(Event::from(TextDelta { agent, call: 1, text: "hi".into() }));
    let note = Arc::new(Event::from(Custom {
        agent,
        kind: "test.note".into(),
        data: serde_json::json!({}),
        durable: false,
    }));
    for event in [delta, note] {
        let err = journal.append(&[message(agent, "a"), event]).await.unwrap_err();
        assert!(matches!(&err, Error::Journal(m) if m.contains("not durable")), "got: {err:?}");
    }
    assert!(load(&journal, agent).await.unwrap().is_empty());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
}

#[tokio::test]
async fn a_new_agent_at_an_id_in_the_file_is_refused_including_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let spawned = |agent, resumed| {
        Arc::new(Event::from(AgentSpawned {
            agent,
            lineage: Lineage::root(),
            policy: "p".into(),
            name: None,
            resumed,
            after: None,
            tool_use: None,
            lifetime: None,
        }))
    };
    let agent = AgentId::new();
    {
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal.append(&[spawned(agent, false), message(agent, "hi")]).await.unwrap();
        let err = journal.append(&[spawned(agent, false)]).await.unwrap_err();
        assert!(matches!(err, Error::AlreadyJournaled(a) if a == agent), "got: {err:?}");
    }
    let journal = JsonlJournal::open(&path).await.unwrap();
    let err = journal.append(&[message(agent, "more"), spawned(agent, false)]).await.unwrap_err();
    assert!(matches!(err, Error::AlreadyJournaled(a) if a == agent), "got: {err:?}");
    assert_eq!(load(&journal, agent).await.unwrap().len(), 2, "nothing appended");
    journal.append(&[spawned(agent, true)]).await.unwrap();
    let other = AgentId::new();
    journal.append(&[spawned(other, false)]).await.unwrap();
}

/// Another program overwrites the first of an agent's records, which a read of the last ones does
/// not come to.
#[tokio::test]
async fn the_end_of_an_agent_is_read_without_what_precedes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.jsonl");
    let agent = AgentId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let messages: Vec<_> = (0..300).map(|i| message(agent, &i.to_string())).collect();
    journal.append(&messages).await.unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let first = text.lines().position(|line| line.contains(&agent.to_string())).unwrap();
    let at: usize = text.lines().take(first).map(|line| line.len() + 1).sum();
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(std::io::SeekFrom::Start(at as u64)).unwrap();
    file.write_all(b"#").unwrap();
    load(&journal, agent).await.unwrap_err();
    let end: Vec<Record> = journal.load_back(agent, None).take(100).try_collect().await.unwrap();
    let newest_first: Vec<_> = messages.into_iter().rev().take(100).collect();
    assert_eq!(end.into_iter().map(|record| record.event).collect::<Vec<_>>(), newest_first);
}
