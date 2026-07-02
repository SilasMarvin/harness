use std::sync::Arc;

use futures::StreamExt;
use harness_core::content::Message;
use harness_core::event::AgentFinished;
use harness_core::event::MessageAppended;
use harness_core::event::Unknown;
use harness_core::journal::Journal;
use harness_core::journal::project;
use journal_jsonl::JsonlJournal;

#[tokio::test(flavor = "multi_thread")]
async fn journal_round_trips_known_events_and_falls_back_for_unknown() {
    let dir = tempdir();
    let path = dir.join("journal.jsonl");
    let journal = JsonlJournal::new(&path);

    let agent = harness_core::AgentId::alloc();
    let record1 = harness_core::Record {
        seq: 0,
        ts_millis: 100,
        agent,
        event: Arc::new(MessageAppended { agent, message: Arc::new(Message::user("hi")) })
            as Arc<dyn harness_core::event::Event>,
    };
    let record2 = harness_core::Record {
        seq: 1,
        ts_millis: 200,
        agent,
        event: Arc::new(AgentFinished { agent, error: None })
            as Arc<dyn harness_core::event::Event>,
    };
    journal.append(&record1).await.unwrap();
    journal.append(&record2).await.unwrap();

    let raw = std::fs::read_to_string(&path).unwrap();
    let bogus_line = "{\"seq\":2,\"ts_millis\":300,\"agent\":1,\"event\":{\"event\":\"custom_plugin_event\",\"agent\":1,\"data\":{\"x\":42}}}";
    let mut combined = raw;
    combined.push_str(bogus_line);
    combined.push('\n');
    std::fs::write(&path, combined).unwrap();

    let mut stream = journal.load(agent);
    let mut loaded = Vec::new();
    while let Some(item) = stream.next().await {
        loaded.push(item.unwrap());
    }
    assert_eq!(loaded.len(), 3);
    assert!(loaded[0].event.as_any().downcast_ref::<MessageAppended>().is_some());
    assert!(loaded[1].event.as_any().downcast_ref::<AgentFinished>().is_some());
    assert!(loaded[2].event.as_any().downcast_ref::<Unknown>().is_some());

    let records: Vec<harness_core::Record> = loaded.into_iter().collect();
    let history = project(records);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].role, harness_core::Role::USER);
}

fn tempdir() -> std::path::PathBuf {
    let base = std::env::temp_dir();
    let unique = format!("harness-journal-{}", std::process::id());
    let p = base.join(unique);
    std::fs::create_dir_all(&p).unwrap();
    p
}
