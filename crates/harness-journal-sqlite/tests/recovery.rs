//! Files that are not databases, a write-ahead log cut short by a crash, databases another program
//! changed, and events that are hard to read back.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::TryStreamExt;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Record;
use harness_core::StopReason;
use harness_core::event::AgentSpawned;
use harness_core::event::ContextCheckpoint;
use harness_core::event::Custom;
use harness_core::event::MessageAppended;
use harness_core::text_content;
use harness_journal_sqlite::SqliteJournal;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::Turns;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

async fn open(path: &Path) -> SqliteJournal {
    SqliteJournal::open(path, Duration::from_secs(60), Duration::from_secs(5)).await.unwrap()
}

fn note(agent: AgentId, data: Value) -> Arc<Event> {
    Arc::new(Event::from(Custom { agent, kind: "note".into(), data, durable: true }))
}

fn message(agent: AgentId, message: Message, stop: Option<StopReason>) -> Arc<Event> {
    Arc::new(Event::from(MessageAppended {
        agent,
        message: Arc::new(message),
        usage: None,
        stop,
        counted: false,
    }))
}

fn checkpoint(agent: AgentId, messages: Vec<Message>, turn: u32) -> Arc<Event> {
    Arc::new(Event::from(ContextCheckpoint {
        agent,
        version: ContextCheckpoint::VERSION,
        lineage: Lineage::root(),
        messages: messages.into_iter().map(Arc::new).collect(),
        turn,
        last_stop: None,
        last_usage: None,
        interrupted: false,
    }))
}

fn chat() -> Arc<Chat> {
    Arc::new(Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(1).unwrap(),
    }))
}

async fn load(journal: &SqliteJournal, agent: AgentId) -> Vec<Record> {
    journal.load(agent).try_collect().await.unwrap()
}

#[tokio::test]
async fn a_file_that_is_not_a_database_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    for bytes in [b"a one-line file with no newline".to_vec(), vec![b'x'; 10_000], vec![0; 100]] {
        std::fs::write(&path, &bytes).unwrap();
        let opened = SqliteJournal::open(&path, Duration::from_secs(1), Duration::ZERO).await;
        assert!(opened.is_err(), "{} bytes", bytes.len());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn journals_opening_one_new_file_at_once_all_open() {
    for _ in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let opens = (0..16).map(|_| {
            let path = path.clone();
            tokio::spawn(async move { open(&path).await })
        });
        for journal in futures::future::join_all(opens).await {
            let agent = AgentId::new();
            journal.unwrap().append(&[note(agent, json!(1))]).await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_cut_anywhere_in_the_last_append_keeps_every_append_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let log_path = dir.path().join("journal.db-wal");
    let agent = AgentId::new();
    let journal = open(&path).await;
    let append = async |first: u64| {
        // Large enough to spread each append over several pages.
        let batch = [0, 1, 2].map(|i| note(agent, json!([first + i, "x".repeat(3000)])));
        journal.append(&batch).await.unwrap();
        std::fs::metadata(&log_path).unwrap().len() as usize
    };
    append(0).await;
    let start = append(3).await;
    let end = append(6).await;
    // Read while the journal is open: closing it would move the log into the database.
    let (database, log) = (std::fs::read(&path).unwrap(), std::fs::read(&log_path).unwrap());
    const FRAME: usize = 24 + 4096;
    let edges = |cut: &usize| (cut - 32) % FRAME < 26 || (cut - 32) % FRAME > FRAME - 3;
    let cuts = (start..=end).filter(|cut| edges(cut) || cut % 499 == 0);
    futures::stream::iter(cuts)
        .for_each_concurrent(32, |cut| {
            let copy = dir.path().join(format!("{cut}.db"));
            let (database, log) = (&database, &log);
            async move {
                std::fs::write(&copy, database).unwrap();
                std::fs::write(copy.with_extension("db-wal"), &log[..cut]).unwrap();
                let journal = open(&copy).await;
                let kept = if cut == end { 9 } else { 6 };
                assert_eq!(load(&journal, agent).await.len(), kept, "cut {cut} of {end}");
                journal.append(&[note(agent, json!("next"))]).await.unwrap();
                assert_eq!(load(&journal, agent).await.len(), kept + 1, "cut {cut} of {end}");
            }
        })
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn appends_fail_once_the_database_file_is_gone_or_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = AgentId::new();
    let journal = open(&path).await;
    journal.append(&[note(agent, json!(1))]).await.unwrap();
    std::fs::rename(&path, dir.path().join("moved.db")).unwrap();
    for replacement in [None, Some("another file")] {
        if let Some(text) = replacement {
            std::fs::write(&path, text).unwrap();
        }
        let error = journal.append(&[note(agent, json!(2))]).await.unwrap_err().to_string();
        assert!(error.contains("deleted or replaced"), "got: {error}");
    }
}

/// SQLite would go on, and the next open would find a new database there.
#[tokio::test]
async fn appends_fail_once_the_database_file_is_emptied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = AgentId::new();
    let journal = open(&path).await;
    journal.append(&[note(agent, json!(1))]).await.unwrap();
    std::fs::File::create(&path).unwrap();
    let error = journal.append(&[note(agent, json!(2))]).await.unwrap_err().to_string();
    assert!(error.contains("emptied"), "got: {error}");
}

#[tokio::test]
async fn an_append_past_the_last_sequence_number_keeps_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = AgentId::new();
    let journal = open(&path).await;
    journal.append(&[note(agent, json!(1))]).await.unwrap();
    let largest = i64::MAX - 1;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE sqlite_sequence SET seq = ?1", [largest - 1])
        .unwrap();
    let batch = [note(agent, json!(2)), note(agent, json!(3))];
    let error = journal.append(&batch).await.unwrap_err().to_string();
    assert!(error.contains("no sequence numbers are left"), "got: {error}");
    assert_eq!(load(&journal, agent).await.len(), 1);
    journal.append(&batch[..1]).await.unwrap();
    assert!(journal.append(&batch[1..]).await.is_err());
    let seqs: Vec<u64> = journal.scan(0).map_ok(|r| r.seq).try_collect().await.unwrap();
    assert_eq!(seqs, [1, largest as u64]);
}

#[tokio::test]
async fn a_record_that_does_not_load_is_named_after_the_ones_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = AgentId::new();
    let journal = open(&path).await;
    journal.append(&[1, 2, 3, 4].map(|i| note(agent, json!(i)))).await.unwrap();
    let deep = format!(r#"{{"event":"x","a":{}{}}}"#, "[".repeat(900), "]".repeat(900));
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE harness_records SET event = ?1 WHERE seq = 3", [deep])
        .unwrap();
    let mut scan = journal.scan(0);
    assert_eq!(scan.next().await.unwrap().unwrap().seq, 1);
    assert_eq!(scan.next().await.unwrap().unwrap().seq, 2);
    let error = scan.next().await.unwrap().unwrap_err().to_string();
    assert!(error.contains("record 3"), "got: {error}");
    assert_eq!(journal.scan(4).try_collect::<Vec<_>>().await.unwrap().len(), 1, "past it");
}

/// One among the first of an agent's records, which a read of the last ones does not come to.
#[tokio::test]
async fn the_end_of_an_agent_is_read_without_what_precedes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = AgentId::new();
    let journal = open(&path).await;
    let notes: Vec<_> = (0..300).map(|i| note(agent, json!(i))).collect();
    journal.append(&notes).await.unwrap();
    let database = rusqlite::Connection::open(&path).unwrap();
    database.execute("UPDATE harness_records SET event = '{}' WHERE seq = 3", []).unwrap();
    let end: Vec<Record> = journal.load_back(agent, None).take(100).try_collect().await.unwrap();
    assert_eq!((end[0].seq, end[99].seq), (300, 201));
    let mut start = journal.load_back(agent, Some(6));
    assert_eq!(start.next().await.unwrap().unwrap().seq, 5);
    assert_eq!(start.next().await.unwrap().unwrap().seq, 4);
    let error = start.next().await.unwrap().unwrap_err().to_string();
    assert!(error.contains("record 3"), "after the ones above it: {error}");

    let plan = "EXPLAIN QUERY PLAN SELECT seq, ts_millis, event FROM harness_records
        WHERE agent = ?1 AND seq <= ?2 ORDER BY seq DESC LIMIT ?3";
    let mut plan = database.prepare(plan).unwrap();
    let steps = plan.query_map((agent.to_string(), 300, 64), |row| row.get::<_, String>(3));
    let steps: Vec<String> = steps.unwrap().map(Result::unwrap).collect();
    assert_eq!(steps.len(), 1, "it sorts nothing: {steps:?}");
    assert!(steps[0].contains("harness_records_agent (agent=? AND seq<?)"), "{steps:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn input_as_deep_as_a_provider_can_parse_resumes_and_scans() {
    let dir = tempfile::tempdir().unwrap();
    let journal = open(&dir.path().join("journal.db")).await;
    let harness = Harness::builder(Arc::new(journal.clone())).build();
    let deepest = format!("{}1{}", "{\"a\":".repeat(127), "}".repeat(127));
    let input: Value = serde_json::from_str(&deepest).unwrap();
    let agent = |steps| Agent::new(Arc::new(ScriptedProvider::new(steps)), chat());
    let steps = vec![Step::tool_use("a", "unknown", input), Step::text("done")];
    let first = harness.spawn(agent(steps)).prompt("go").execute().await.unwrap();
    assert_eq!(first.join().await.unwrap().text(), "done");
    let resumed = harness.resume(first.id(), agent(vec![Step::text("more")]));
    let resumed = resumed.prompt("again").execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "more");
    journal.scan(0).try_collect::<Vec<_>>().await.unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn load_resume_reads_one_state_while_what_it_reads_is_superseded() {
    let dir = tempfile::tempdir().unwrap();
    let journal = open(&dir.path().join("journal.db")).await;
    let agent = AgentId::new();
    let old = |i: u32| message(agent, Message::user(i.to_string()), None);
    journal.append(&[checkpoint(agent, vec![], 0)]).await.unwrap();
    journal.append(&(0..200).map(old).collect::<Vec<_>>()).await.unwrap();
    let mut resume = journal.load_resume(agent);
    let mut records = vec![resume.next().await.unwrap().unwrap()];
    let summary = checkpoint(agent, vec![Message::user("summary")], 0);
    journal.append(&[summary]).await.unwrap();
    journal.remove_superseded(agent).await.unwrap();
    records.extend(resume.try_collect::<Vec<_>>().await.unwrap());
    assert_eq!(harness_core::history(records).unwrap().len(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_service_serves_the_same_with_and_without_superseded_records() {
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
    let serving = |agent, requests_only: bool| {
        let kind = "harness_policies.service.serving".into();
        let data = json!({ "requests_only": requests_only });
        Arc::new(Event::from(Custom { agent, kind, data, durable: true }))
    };
    let user = |agent, text: &str| message(agent, Message::user(text), None);
    let answer = |agent| message(agent, Message::assistant("answer"), Some(StopReason::EndTurn));
    let summary = |agent| checkpoint(agent, vec![Message::user("summary, input pending")], 1);
    // How an agent's records end before a checkpoint that leaves input pending, and whether a
    // service resuming it has input to serve.
    type Records = Box<dyn Fn(AgentId) -> Vec<Arc<Event>>>;
    let cases: [(&str, Records, bool); 4] = [
        (
            "a prompt given on resume, after a request",
            Box::new(move |a| {
                let request = [spawned(a, false), serving(a, true), user(a, "request"), answer(a)];
                let resumed = [spawned(a, true), user(a, "prompt"), summary(a)];
                request.into_iter().chain(resumed).collect()
            }),
            true,
        ),
        (
            "a prompt given on resume, after new instructions",
            Box::new(move |a| {
                let request = [spawned(a, false), serving(a, true), user(a, "request"), answer(a)];
                let resumed = [spawned(a, true), summary(a), user(a, "prompt"), summary(a)];
                request.into_iter().chain(resumed).collect()
            }),
            true,
        ),
        (
            "a request, after a prompt",
            Box::new(move |a| {
                let prompt = [spawned(a, false), user(a, "prompt"), answer(a)];
                let request = [serving(a, true), user(a, "request"), summary(a)];
                prompt.into_iter().chain(request).collect()
            }),
            false,
        ),
        (
            "a send, after a request",
            Box::new(move |a| {
                let request = [spawned(a, false), serving(a, true), user(a, "request"), answer(a)];
                let send = [serving(a, false), user(a, "send"), summary(a)];
                request.into_iter().chain(send).collect()
            }),
            true,
        ),
    ];
    for (case, records, served) in cases {
        for removals in 0..=2 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("journal.db");
            let agent = AgentId::new();
            let records = records(agent);
            let spawns = |event: &Arc<Event>| matches!(**event, Event::AgentSpawned(_));
            // Each run in a journal of its own, since a journal holds the agents it starts.
            for run in records.chunk_by(|_, next| !spawns(next)) {
                open(&path).await.append(run).await.unwrap();
            }
            let journal = open(&path).await;
            for _ in 0..removals {
                journal.remove_superseded(agent).await.unwrap();
            }
            let harness = Harness::builder(Arc::new(journal)).build();
            let provider = Arc::new(ScriptedProvider::new(vec![Step::text("served")]));
            let service = Agent::new(provider.clone(), Arc::new(Service::new(chat())));
            let resumed = harness.resume(agent, service).execute().await.unwrap();
            resumed.close_inbox();
            resumed.join().await.unwrap();
            assert_eq!(provider.calls(), served as usize, "{case}, removed {removals} times");
            harness.shutdown().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_a_busy_database_failed_can_be_resumed() {
    let guard = Duration::from_secs(20);
    let service = |steps: Vec<Step>| {
        Agent::new(Arc::new(ScriptedProvider::new(steps)), Arc::new(Service::new(chat())))
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let journal = SqliteJournal::open(&path, Duration::from_millis(20), Duration::from_millis(50));
    let harness = Harness::builder(Arc::new(journal.await.unwrap())).build();
    let agent = service(vec![Step::text("one"), Step::text("two")]);
    let handle = harness.spawn(agent).execute().await.unwrap();
    let me = harness.endpoint();
    me.request(handle.id(), text_content("first"), guard).await.unwrap();

    // Another program holds the write lock for longer than the busy timeout.
    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    me.request(handle.id(), text_content("second"), guard).await.unwrap_err();
    let failed = tokio::time::timeout(guard, handle.join()).await.unwrap();
    assert!(matches!(failed, Err(Error::Journal(_))), "{failed:?}");
    other.execute_batch("ROLLBACK").unwrap();

    let again = service(vec![Step::text("three")]);
    let resumed = harness.resume(handle.id(), again).execute().await;
    let resumed = resumed.map(|handle| handle.id());
    harness.shutdown().await;
    assert_eq!(resumed.unwrap(), handle.id());
}
