//! Files that are not journals, journals damaged by a crash or by another program, and events that
//! are hard to read back.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;

use futures::FutureExt;
use futures::TryStreamExt;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Record;
use harness_core::StopReason;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::event::AgentInterrupted;
use harness_core::event::AgentSpawned;
use harness_core::event::Custom;
use harness_core::event::MessageAppended;
use harness_core::text_content;
use harness_journal_jsonl::JsonlJournal;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;

fn note(agent: AgentId, data: Value) -> Arc<Event> {
    Arc::new(Event::from(Custom { agent, kind: "note".into(), data, durable: true }))
}

fn spawned(agent: AgentId) -> Arc<Event> {
    Arc::new(Event::from(AgentSpawned {
        agent,
        lineage: Lineage::root(),
        policy: "p".into(),
        name: None,
        resumed: false,
        after: None,
        tool_use: None,
        lifetime: None,
    }))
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

fn chat(steps: Vec<Step>) -> (Arc<ScriptedProvider>, Agent) {
    let provider = Arc::new(ScriptedProvider::new(steps));
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(1).unwrap(),
    };
    (provider.clone(), Agent::new(provider, Arc::new(Chat::new(turns))))
}

async fn notes(journal: &JsonlJournal, agent: AgentId) -> Vec<Value> {
    let records: Vec<Record> = journal.load(agent).try_collect().await.unwrap();
    let data = |record: &Record| match &*record.event {
        Event::Custom(custom) => custom.data.clone(),
        other => panic!("{other:?}"),
    };
    records.iter().map(data).collect()
}

fn line(seq: u64, batch: &str, agent: AgentId, data: &str) -> String {
    format!(
        r#"{{"seq":{seq},"ts_millis":1,{batch}"event":{{"event":"custom","agent":"{agent}","kind":"note","data":{data},"durable":true}}}}"#
    )
}

/// Opening `bytes` fails, naming the file, and leaves them as they were.
async fn refused(path: &Path, bytes: &[u8]) -> String {
    std::fs::write(path, bytes).unwrap();
    let shown = String::from_utf8_lossy(&bytes[..bytes.len().min(80)]).into_owned();
    let error = JsonlJournal::open(path).await.err();
    let error = error.unwrap_or_else(|| panic!("opened {shown:?}")).to_string();
    assert!(error.contains(path.to_str().unwrap()), "got: {error}");
    assert_eq!(std::fs::read(path).unwrap(), bytes, "opening changed {shown:?}");
    error
}

#[tokio::test]
async fn a_file_that_is_not_a_journal_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    let files: [&[u8]; 11] = [
        b"a one-line file with no newline",
        b"several lines\nand no newline",
        b"\n",
        b"\n\n",
        b"{\"name\": \"a config\"}",
        b"{\"name\": \"a config\"}\n",
        b"{\"seq\":1,\"name\":\"not a record\"}",
        b"[1, 2, 3]",
        b"\x7fELF\x02\x01\x01\0\0\0",
        b"\0\0\0\0 not only zeros",
        b"\xff\xfe\n",
    ];
    for bytes in files {
        refused(&path, bytes).await;
    }
    // The first append can have been cut this short. Even so, opening does not remove it.
    std::fs::write(&path, "{").unwrap();
    drop(JsonlJournal::open(&path).await.unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"{");
}

/// A file system may have written some pages of an append and not others when the machine stops.
/// The missing ones read as zeros.
#[tokio::test]
async fn a_first_append_whose_first_page_is_a_hole_leaves_an_empty_journal() {
    const PAGE: usize = 4096;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let long = || note(agent, json!("x".repeat(3 * PAGE)));
    let short = || note(agent, json!("short"));
    let written = async |appends: &[&[Arc<Event>]]| {
        let _ = std::fs::remove_file(&path);
        let journal = JsonlJournal::open(&path).await.unwrap();
        for events in appends {
            journal.append(events).await.unwrap();
        }
        std::fs::read(&path).unwrap()
    };
    let with_hole = |bytes: &[u8], len: usize| [&vec![0; len], &bytes[len..]].concat();

    let first = written(&[&[long(), short()]]).await;
    for pages in 1..=3 {
        std::fs::write(&path, with_hole(&first, pages * PAGE)).unwrap();
        let journal = JsonlJournal::open(&path).await.unwrap_or_else(|e| panic!("{e}"));
        let agents: Vec<AgentId> = journal.agents().try_collect().await.unwrap();
        assert!(agents.is_empty());
        journal.append(&[short()]).await.unwrap();
        drop(journal);
        let journal = JsonlJournal::open(&path).await.unwrap();
        assert_eq!(journal.load(agent).try_collect::<Vec<_>>().await.unwrap().len(), 1);
    }
    refused(&path, &with_hole(&first, PAGE - 1)).await;

    let followed = written(&[&[long(), short()], &[short()]]).await;
    let error = refused(&path, &with_hole(&followed, PAGE)).await;
    assert!(error.contains("a later append follows damaged records"), "{error}");

    // Nothing shows that these are journals.
    let one_record = with_hole(&written(&[&[long()]]).await, PAGE);
    let text = [&[0; PAGE][..], b"text\n"].concat();
    for bytes in [one_record, text] {
        let error = refused(&path, &bytes).await;
        assert!(error.contains("holds no acknowledged record"), "{error}");
    }
    refused(&path, &[&[0; PAGE][..], b"text\nmore text\n"].concat()).await;
}

#[tokio::test]
async fn a_complete_line_that_is_not_a_record_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let record = line(0, "", agent, "1");
    let bad = [
        json!({"seq": 1, "event": {"agent": agent}}).to_string(),
        json!({"seq": 1, "ts_millis": 1, "event": {"agent": agent}}).to_string(),
        json!({"seq": 1, "ts_millis": 1, "event": {"event": "x"}}).to_string(),
        json!({"seq": -1, "ts_millis": 1, "event": {"event": "x", "agent": agent}}).to_string(),
        String::new(),
        "{\"seq\":1,\"ts_mil".into(),
        line(0, "", agent, "\"an earlier sequence number again\""),
        line(1, "\"batch\":[0,2],", agent, "1"),
        line(1, "\"batch\":[2,1],", agent, "1"),
        line(1, "\"batch\":[2,2],", agent, "1"),
    ];
    for bad in bad {
        let error = refused(&path, format!("{record}\n{bad}\n").as_bytes()).await;
        assert!(error.contains("line 2"), "{bad}: got: {error}");
    }
    let batch = |seqs: [u64; 2], places: [&str; 2]| {
        let [a, b] = [0, 1].map(|i| line(seqs[i], places[i], agent, "1"));
        format!("{a}\n{b}\n")
    };
    for bytes in [
        batch([0, 1], ["\"batch\":[1,2],", "\"batch\":[1,2],"]),
        batch([0, 1], ["\"batch\":[1,3],", "\"batch\":[2,2],"]),
        batch([0, 1], ["\"batch\":[1,2],", ""]),
        batch([0, 2], ["\"batch\":[1,2],", "\"batch\":[2,2],"]),
    ] {
        refused(&path, bytes.as_bytes()).await;
    }
}

#[tokio::test]
async fn zeros_after_the_last_record_cost_only_what_was_not_acknowledged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let kept = line(0, "", agent, "\"kept\"") + "\n";
    let next = line(1, "", agent, "\"a later append\"") + "\n";
    let tails: [&[u8]; 4] = [
        &[0; 300],
        b"\0\0\0\0\"tail of an unacknowledged record\"}}\n",
        b"\0\0\0\n\0\0\0\n",
        b"{\"seq\":1,\0\0\0\0\"}}\n",
    ];
    for tail in tails {
        std::fs::write(&path, [kept.as_bytes(), tail].concat()).unwrap();
        let journal = JsonlJournal::open(&path).await.unwrap();
        assert_eq!(notes(&journal, agent).await, ["kept"]);
        drop(journal);
        // A record of a later append proves the damaged ones were acknowledged.
        refused(&path, &[kept.as_bytes(), tail, b"\n", next.as_bytes()].concat()).await;
    }
    // The first append can have left nothing but zeros.
    std::fs::write(&path, [0; 5000]).unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    journal.append(&[note(agent, json!("first"))]).await.unwrap();
    drop(journal);
    assert_eq!(notes(&JsonlJournal::open(&path).await.unwrap(), agent).await, ["first"]);
}

#[tokio::test]
async fn a_journal_written_without_batch_marks_still_loads_and_grows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let old = [line(0, "", agent, "0"), line(1, "", agent, "1"), line(7, "", agent, "2")];
    // The last newline is missing, as an editor can leave it: the record is whole, so it counts.
    std::fs::write(&path, old.join("\n")).unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(notes(&journal, agent).await, [0, 1, 2]);
    journal.append(&[note(agent, json!(3))]).await.unwrap();
    journal.append(&[note(agent, json!(4)), note(agent, json!(5))]).await.unwrap();
    assert_eq!(notes(&journal, agent).await, [0, 1, 2, 3, 4, 5]);
    drop(journal);
    let journal = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(notes(&journal, agent).await, [0, 1, 2, 3, 4, 5]);

    let file = std::fs::read_to_string(&path).unwrap();
    let marks: Vec<Value> = file
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["batch"].clone())
        .collect();
    let none = Value::Null;
    assert_eq!(
        marks,
        [none.clone(), none.clone(), none.clone(), none, json!([1, 2]), json!([2, 2])]
    );
}

#[tokio::test]
async fn the_largest_sequence_number_loads_and_leaves_none_for_another_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    std::fs::write(&path, line(u64::MAX - 1, "", agent, "0") + "\n").unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let full = |result: Result<(), Error>| {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("no sequence numbers are left"), "got: {error}");
    };
    full(journal.append(&[note(agent, json!(1)), note(agent, json!(2))]).await);
    journal.append(&[note(agent, json!(1))]).await.unwrap();
    full(journal.append(&[note(agent, json!(2))]).await);
    drop(journal);
    let journal = JsonlJournal::open(&path).await.unwrap();
    full(journal.append(&[note(agent, json!(2))]).await);
    assert_eq!(notes(&journal, agent).await, [0, 1]);
    drop(journal);
    let more = std::fs::read_to_string(&path).unwrap() + &line(3, "", agent, "3") + "\n";
    refused(&path, more.as_bytes()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torn_interrupt_leaves_the_agent_as_it_was_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let tool_use = ToolUse { id: "a".into(), name: "echo".into(), input: json!({}) };
    let asked = Message::new(harness_core::Role::Assistant, vec![Block::ToolUse(tool_use)]);
    let cancelled = ToolResult {
        id: "a".into(),
        content: text_content("cancelled"),
        is_error: true,
        error_kind: None,
    };
    let start = {
        let journal = JsonlJournal::open(&path).await.unwrap();
        let go = message(agent, Message::user("go"), None);
        journal.append(&[spawned(agent), go]).await.unwrap();
        journal.append(&[message(agent, asked, Some(StopReason::ToolUse))]).await.unwrap();
        let start = std::fs::metadata(&path).unwrap().len() as usize;
        let interrupt = [
            message(agent, Message::tool_results(vec![cancelled]), None),
            Arc::new(Event::from(AgentInterrupted { agent, note: false })),
        ];
        journal.append(&interrupt).await.unwrap();
        start
    };
    let whole = std::fs::read(&path).unwrap();
    let first_line = start + whole[start..].iter().position(|b| *b == b'\n').unwrap() + 1;
    for (cut, interrupted) in [
        (whole.len(), true),
        (whole.len() - 5, false),
        (first_line, false),
        (first_line - 5, false),
    ] {
        std::fs::write(&path, &whole[..cut]).unwrap();
        let journal = Arc::new(JsonlJournal::open(&path).await.unwrap());
        let records: Vec<Record> = journal.load(agent).try_collect().await.unwrap();
        assert_eq!(records.len(), if interrupted { 5 } else { 3 }, "cut {cut}");
        let harness = Harness::builder(journal).build();
        let (provider, resumed) = chat(vec![Step::text("done")]);
        let resumed = harness.resume(agent, resumed).execute().await.unwrap();
        let result = resumed.join().await;
        assert_eq!(matches!(result, Err(Error::Interrupted)), interrupted, "cut {cut}: {result:?}");
        assert_eq!(provider.calls(), if interrupted { 0 } else { 1 }, "cut {cut}");
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torn_spawn_leaves_no_agent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let journal = JsonlJournal::open(&path).await.unwrap();
    let start = [spawned(agent), message(agent, Message::user("go"), None)];
    journal.append(&start).await.unwrap();
    drop(journal);
    let whole = std::fs::read(&path).unwrap();
    std::fs::write(&path, &whole[..whole.len() - 5]).unwrap();
    let journal = Arc::new(JsonlJournal::open(&path).await.unwrap());
    let harness = Harness::builder(journal.clone()).build();
    let result = harness.resume(agent, chat(vec![]).1).execute().await.map(|_| ());
    assert!(matches!(result, Err(Error::NotJournaled(id)) if id == agent), "got: {result:?}");
    journal.append(&start).await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn input_as_deep_as_a_provider_can_parse_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(JsonlJournal::open(dir.path().join("journal")).await.unwrap());
    let harness = Harness::builder(journal).build();
    let deepest = format!("{}1{}", "{\"a\":".repeat(127), "}".repeat(127));
    let input: Value = serde_json::from_str(&deepest).unwrap();
    let (_, agent) = chat(vec![Step::tool_use("a", "unknown", input), Step::text("done")]);
    let agent = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(agent.join().await.unwrap().text(), "done");
    let (_, resumed) = chat(vec![Step::text("more")]);
    let resumed = harness.resume(agent.id(), resumed).prompt("again").execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "more");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_hostile_record_fails_its_own_load_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let (hostile, other) = (AgentId::new(), AgentId::new());
    let deep = format!("{}{}", "[".repeat(300_000), "]".repeat(300_000));
    let lines = [line(0, "", hostile, &deep), line(1, "", other, "1")];
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let journal = JsonlJournal::open(&path).await.unwrap();
    assert_eq!(notes(&journal, other).await, [1]);
    let error = journal.load(hostile).try_collect::<Vec<_>>().await.unwrap_err().to_string();
    assert!(error.contains("record at byte 0") && error.contains("levels deep"), "got: {error}");
}

/// Appending fails, saying `why`, and leaves the file at `path` as it is.
async fn append_refused(journal: &JsonlJournal, agent: AgentId, path: &Path, why: &str) {
    let before = std::fs::read(path).ok();
    let error = journal.append(&[note(agent, json!("lost"))]).await.unwrap_err().to_string();
    assert!(error.contains(why), "got: {error}");
    assert_eq!(std::fs::read(path).ok(), before);
}

#[tokio::test]
async fn appends_fail_once_another_program_changed_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    for change in ["cut", "add"] {
        let _ = std::fs::remove_file(&path);
        let journal = JsonlJournal::open(&path).await.unwrap();
        journal.append(&[note(agent, json!(1))]).await.unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        match change {
            "cut" => bytes.truncate(10),
            _ => bytes.extend_from_slice(b"a line from elsewhere\n"),
        }
        std::fs::write(&path, bytes).unwrap();
        append_refused(&journal, agent, &path, "another program changed the file").await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_journal_follows_its_file_and_not_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let [path, link, moved] = ["journal", "link", "moved"].map(|name| dir.path().join(name));
    let agent = AgentId::new();
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let journal = JsonlJournal::open(&link).await.unwrap();
    journal.append(&[note(agent, json!(1))]).await.unwrap();
    for other in [&path, &link] {
        let error = JsonlJournal::open(other).await.err().unwrap().to_string();
        assert!(error.contains("still open"), "got: {error}");
    }
    std::fs::rename(&path, &moved).unwrap();
    std::fs::write(&path, "another file").unwrap();
    journal.append(&[note(agent, json!(2))]).await.unwrap();
    assert_eq!(notes(&journal, agent).await, [1, 2]);
    assert_eq!(std::fs::read(&path).unwrap(), b"another file");
    std::fs::remove_file(&moved).unwrap();
    append_refused(&journal, agent, &path, "deleted").await;
}

#[cfg(unix)]
#[tokio::test]
async fn only_a_regular_file_can_be_a_journal() {
    let error = JsonlJournal::open("/dev/null").await.err().unwrap().to_string();
    assert!(error.contains("not a regular file"), "got: {error}");
    let dir = tempfile::tempdir().unwrap();
    assert!(JsonlJournal::open(dir.path()).await.is_err());
}

#[test]
fn an_append_outlives_the_runtime_it_was_started_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    let agent = AgentId::new();
    let runtime = || tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let last = runtime();
    let journal = last.block_on(JsonlJournal::open(&path)).unwrap();
    for batch in 0..10 {
        let big = "x".repeat(1 << 20);
        let events = [0, 1, 2].map(|i| note(agent, json!([batch, i, &big])));
        let stopped = runtime();
        // Polled once, which starts it.
        stopped.block_on(async { drop(journal.append(&events).now_or_never()) });
        stopped.shutdown_background();
        last.block_on(journal.append(&[note(agent, json!([batch, 3, ""]))])).unwrap();
    }
    drop(journal);
    let journal = last.block_on(JsonlJournal::open(&path)).unwrap();
    let found = last.block_on(notes(&journal, agent));
    for batch in 0..10 {
        let places: Vec<u64> = found
            .iter()
            .filter(|note| note[0] == json!(batch))
            .map(|note| note[1].as_u64().unwrap())
            .collect();
        assert!(places == [0, 1, 2, 3] || places == [3], "batch {batch}: {places:?}");
    }
}
