use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Error;
use harness_core::ErrorKind;
use harness_core::Event;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::LastRun;
use harness_core::Lifetime;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Record;
use harness_core::RunEnd;
use harness_core::RunFailure;
use harness_core::StopReason;
use harness_core::Usage;
use harness_core::event::AgentFinished;
use harness_core::event::AgentInterrupted;
use harness_core::event::AgentSpawned;
use harness_core::event::ContextCheckpoint;
use harness_core::event::Custom;
use harness_core::event::Lagged;
use harness_core::event::MessageAppended;
use harness_core::event::ModelAttemptDiscarded;
use harness_core::event::ModelCallCompleted;
use harness_core::event::TextDelta;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// The storage of one journal under test, for [`check_journal`] and [`check_journal_read`].
#[async_trait]
pub trait JournalStore: Send + Sync {
    /// The journal that keeps its records here.
    type Journal: Journal + 'static;

    /// Opens the journal, holding every record appended through the ones opened before. Those
    /// have been dropped, unless [`shared`](Self::shared) says they need not be.
    async fn open(&self) -> Arc<Self::Journal>;

    /// Whether several journals may be open on this storage at once. `false` by default.
    fn shared(&self) -> bool {
        false
    }

    /// Whether, of the journals open on this storage at once, a resume through one takes an agent
    /// from the one that runs it, which can then no longer finish it. `false` by default: a journal
    /// refuses to resume an agent that another one runs. Either refusal is an
    /// [`Error::HeldElsewhere`].
    fn resume_takes_over(&self) -> bool {
        false
    }
}

/// Checks that a journal does what [`Journal`] documents, panicking with the first promise it
/// breaks. `new_store` makes empty storage, once for each group of checks. Needs a Tokio runtime,
/// and finds more on a multi-threaded one.
///
/// It checks that:
///
/// - every durable event loads back as it was appended, in order, before and after reopening;
/// - an append is refused whole when one of its events is not durable, belongs to no agent, or
///   could not be loaded again, however deep that event nests;
/// - a new agent is refused at an id with records, for good, and one of several concurrent appends
///   starting an agent wins;
/// - a resume that names the newest record it read is refused once the agent has a newer one, and
///   one of several concurrent appends resuming an agent wins;
/// - an append whose future is dropped keeps all of its events or none;
/// - `load_from` yields what `load` does from the given sequence on, whatever that is, and
///   `load_back` what `load` does below it, newest first and without what is appended meanwhile;
/// - `load_resume` starts at the newest context checkpoint, and `agents` lists every agent once;
/// - after every append that a run can end in, `last_run` says how the run stands, and
///   `agents_with_work_left` lists the agent exactly if that has work left and ran under the
///   runtime;
/// - an agent whose last run was cut short can be finished again, as an abandon does.
///
/// It does not cut the storage as a crash would, or make it fail; a journal needs tests of its own
/// for those.
///
/// ```no_run
/// # use std::sync::Arc;
/// # use harness_testing::{JournalStore, MemoryJournal, check_journal};
/// struct Memory(Arc<MemoryJournal>);
///
/// #[async_trait::async_trait]
/// impl JournalStore for Memory {
///     type Journal = MemoryJournal;
///     async fn open(&self) -> Arc<MemoryJournal> {
///         self.0.clone()
///     }
/// }
///
/// # async fn test() {
/// check_journal(|| Memory(Arc::new(MemoryJournal::new()))).await;
/// # }
/// ```
pub async fn check_journal<S: JournalStore>(new_store: impl Fn() -> S) {
    checked("an empty journal", empty(&new_store())).await;
    checked("every event loads back", round_trip(&new_store())).await;
    checked("order and agents", order(&new_store())).await;
    checked("refused appends", refusals(&new_store())).await;
    checked("new agents", new_agents(&new_store())).await;
    checked("resumed agents", resumed_agents(&new_store())).await;
    checked("concurrent resumes", concurrent_resumes(&new_store())).await;
    checked("a resume while the agent finishes", resume_and_finish(&new_store())).await;
    checked("load_from and load_back", from_a_sequence(&new_store())).await;
    checked("load_resume", resume(&new_store())).await;
    checked("last_run and agents_with_work_left", last_runs(&new_store())).await;
    checked("concurrent appends", concurrent(&new_store())).await;
    checked("dropped appends", dropped(&new_store())).await;
}

/// Checks that a journal does what [`JournalRead`] documents, as [`check_journal`] does for
/// [`Journal`], which it does not repeat.
pub async fn check_journal_read<S: JournalStore>(new_store: impl Fn() -> S)
where
    S::Journal: JournalRead,
{
    checked("scan and head", scan(&new_store())).await;
    checked("tail", tail(&new_store())).await;
}

/// Runs one group of checks, failing it if it hangs.
async fn checked(what: &str, check: impl Future<Output = ()>) {
    if tokio::time::timeout(Duration::from_secs(60), check).await.is_err() {
        panic!("{what}: the journal did not finish within a minute");
    }
}

fn event(event: impl Into<Event>) -> Arc<Event> {
    Arc::new(event.into())
}

fn spawned(agent: AgentId, resumed: bool) -> Arc<Event> {
    spawned_after(agent, resumed, None)
}

/// A resume of `agent` that read its records up to sequence `after`.
fn resumed(agent: AgentId, after: u64) -> Arc<Event> {
    spawned_after(agent, true, Some(after))
}

fn spawned_after(agent: AgentId, resumed: bool, after: Option<u64>) -> Arc<Event> {
    event(AgentSpawned {
        agent,
        lineage: Lineage::root(),
        policy: "conformance".into(),
        name: None,
        resumed,
        after,
        tool_use: None,
        lifetime: None,
    })
}

fn finished(agent: AgentId) -> Arc<Event> {
    event(AgentFinished { agent, message: None, error: None, error_kind: None, cancel_cause: None })
}

fn note(agent: AgentId, data: Value) -> Arc<Event> {
    event(Custom { agent, kind: "conformance.note".into(), data, durable: true })
}

fn message(agent: AgentId, text: &str) -> Arc<Event> {
    event(MessageAppended {
        agent,
        message: Arc::new(Message::user(text)),
        usage: None,
        stop: None,
        counted: false,
    })
}

fn checkpoint(agent: AgentId, version: u32) -> Arc<Event> {
    event(ContextCheckpoint {
        agent,
        version,
        lineage: Lineage::root(),
        messages: vec![Arc::new(Message::user("summary"))],
        turn: 0,
        last_stop: None,
        last_usage: None,
        interrupted: true,
    })
}

/// `levels` arrays, one inside the other.
fn nested(levels: usize) -> Value {
    (0..levels).fold(json!(1), |inner, _| Value::Array(vec![inner]))
}

fn json_of(event: &Event) -> Value {
    serde_json::to_value(event).unwrap()
}

async fn load(journal: &dyn Journal, agent: AgentId) -> Vec<Record> {
    journal.load(agent).try_collect().await.unwrap_or_else(|e| panic!("load failed: {e}"))
}

async fn append(journal: &dyn Journal, events: &[Arc<Event>]) {
    journal.append(events).await.unwrap_or_else(|e| panic!("append failed: {e}"));
}

/// Checks that `agent`'s records hold exactly `events`, with increasing sequence numbers.
async fn holds(journal: &dyn Journal, agent: AgentId, events: &[Arc<Event>], when: &str) {
    let records = load(journal, agent).await;
    let loaded: Vec<Value> = records.iter().map(|r| json_of(&r.event)).collect();
    let expected: Vec<Value> = events.iter().map(|e| json_of(e)).collect();
    assert_eq!(loaded.len(), expected.len(), "{when}: how many records load");
    for (loaded, expected) in loaded.iter().zip(&expected) {
        assert_eq!(loaded, expected, "{when}: an event loads as it was appended");
    }
    let increasing = records.windows(2).all(|pair| pair[0].seq < pair[1].seq);
    assert!(increasing, "{when}: sequence numbers increase");
}

async fn agents(journal: &dyn Journal) -> Vec<AgentId> {
    journal.agents().try_collect().await.unwrap_or_else(|e| panic!("agents failed: {e}"))
}

async fn empty<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let agent = AgentId::new();
    append(&*journal, &[]).await;
    assert_eq!(agents(&*journal).await, [], "an empty journal has no agents");
    holds(&*journal, agent, &[], "an empty journal").await;
    let resume: Vec<Record> = journal.load_resume(agent).try_collect().await.unwrap();
    assert!(resume.is_empty(), "load_resume of an unknown agent is empty");
    let from: Vec<Record> = journal.load_from(agent, 0).try_collect().await.unwrap();
    assert!(from.is_empty(), "load_from of an unknown agent is empty");
    assert!(load_back(&*journal, agent, None).await.is_empty(), "nor has load_back any");
}

/// One of every durable event, and values a storage format can get wrong.
fn every_event(agent: AgentId) -> Vec<Arc<Event>> {
    let usage = Usage { input_tokens: u64::MAX, output_tokens: 1, ..Usage::default() };
    let unknown = json!({"event": "conformance_gone", "agent": agent, "x": {"y": [1, null]}});
    let needy = json!({"event": "conformance_gone", "agent": agent, "needs": ["conformance_gone"]});
    let unknown_block = json!({
        "event": "message_appended", "agent": agent,
        "message": {"role": "user", "content": [{"type": "conformance_gone", "x": [1]}]},
    });
    // About a third of all floats change unless their JSON is parsed exactly.
    let floats = (1..100_u64).map(|i| f64::from_bits(i.wrapping_mul(0x9E37_79B9_7F4A_7C15)));
    let floats: Vec<f64> = floats.filter(|float| float.is_finite()).collect();
    vec![
        spawned(agent, false),
        note(agent, json!(floats)),
        message(agent, "newlines \n\r\u{2028}, \0, \"quotes\", \\ and 日本語 🦀"),
        message(agent, ""),
        event(MessageAppended {
            agent,
            message: Arc::new(Message::assistant("reply")),
            usage: Some(usage),
            stop: Some(StopReason::EndTurn),
            counted: false,
        }),
        event(ModelCallCompleted {
            agent,
            call: 1,
            turn: None,
            attempt: Some(2),
            model: Some("model".into()),
            stop: StopReason::EndTurn,
            usage,
        }),
        event(ModelAttemptDiscarded {
            agent,
            call: 1,
            turn: None,
            attempt: 1,
            model: "model".into(),
            usage,
            partial: true,
            error: Some("boom".into()),
            error_kind: None,
        }),
        event(AgentInterrupted { agent, note: true }),
        note(agent, json!({"\0": [i64::MIN, u64::MAX, 0.1 + 0.2, 5e-324, 1.7976931348623157e308]})),
        // As deep as an event may nest.
        note(agent, nested(255)),
        note(agent, json!("x".repeat(2 << 20))),
        Arc::new(serde_json::from_value(unknown).unwrap()),
        Arc::new(serde_json::from_value(needy).unwrap()),
        Arc::new(serde_json::from_value(unknown_block).unwrap()),
        checkpoint(agent, 1),
        event(AgentFinished {
            agent,
            message: Some(Arc::new(Message::assistant("done"))),
            error: Some("boom".into()),
            error_kind: None,
            cancel_cause: None,
        }),
    ]
}

async fn round_trip<S: JournalStore>(store: &S) {
    let (alone, together) = (AgentId::new(), AgentId::new());
    let journal = store.open().await;
    for event in every_event(alone) {
        append(&*journal, &[event]).await;
    }
    append(&*journal, &every_event(together)).await;
    holds(&*journal, alone, &every_event(alone), "after appending").await;
    holds(&*journal, together, &every_event(together), "after appending").await;
    drop(journal);
    let journal = store.open().await;
    holds(&*journal, alone, &every_event(alone), "after reopening").await;
    holds(&*journal, together, &every_event(together), "after reopening").await;
}

async fn order<S: JournalStore>(store: &S) {
    let (a, b, c) = (AgentId::new(), AgentId::new(), AgentId::new());
    let journal = store.open().await;
    append(&*journal, &[note(b, json!(1)), note(a, json!(2)), note(b, json!(3))]).await;
    append(&*journal, &[note(a, json!(4))]).await;
    holds(&*journal, a, &[note(a, json!(2)), note(a, json!(4))], "one agent of several").await;
    assert_eq!(agents(&*journal).await, [b, a], "agents, in the order of their first records");
    let last = load(&*journal, a).await[1].seq;
    drop(journal);

    let journal = store.open().await;
    append(&*journal, &[note(c, json!(5)), note(a, json!(6))]).await;
    assert_eq!(agents(&*journal).await, [b, a, c], "agents after reopening");
    let records = load(&*journal, c).await;
    assert!(records[0].seq > last, "sequence numbers go on after reopening");
    assert!(records[0].ts_millis > 0, "records are timestamped");
}

async fn refusals<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let agent = AgentId::new();
    let delta = event(TextDelta { agent, call: 1, text: "hi".into() });
    let emitted = event(Custom { agent, kind: "n".into(), data: json!(1), durable: false });
    let orphan: Event = serde_json::from_value(json!({"event": "conformance_gone"})).unwrap();
    let refused = [
        ("telemetry", delta),
        ("an emitted custom event", emitted),
        ("an event about no agent", event(Lagged { dropped: 1 })),
        ("an unknown event without an agent", Arc::new(orphan)),
        ("an event nested deeper than any loads", note(agent, nested(256))),
        ("an event nested deep enough to overflow a stack", note(agent, nested(200_000))),
    ];
    for (what, refused) in refused {
        let batch = [note(agent, json!("before")), refused, note(agent, json!("after"))];
        match journal.append(&batch).await {
            Err(Error::Journal(_)) => {}
            other => panic!("{what} must fail an append with Error::Journal, got {other:?}"),
        }
        holds(&*journal, agent, &[], what).await;
    }
    append(&*journal, &[note(agent, json!("kept"))]).await;
    drop(journal);
    let journal = store.open().await;
    holds(&*journal, agent, &[note(agent, json!("kept"))], "after refused appends").await;
}

async fn new_agents<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let (a, b) = (AgentId::new(), AgentId::new());
    let taken = |result: Result<(), Error>, agent, when: &str| match result {
        Err(Error::AlreadyJournaled(refused)) if refused == agent => {}
        other => panic!("{when}: expected AlreadyJournaled({agent}), got {other:?}"),
    };
    append(&*journal, &[spawned(a, false), message(a, "hi")]).await;
    let batch = [note(b, json!(1)), spawned(a, false)];
    taken(journal.append(&batch).await, a, "a second start");
    let batch = [spawned(b, false), spawned(b, false)];
    taken(journal.append(&batch).await, b, "two starts in one append");
    let batch = [note(b, json!(1)), spawned(b, false)];
    taken(journal.append(&batch).await, b, "a start after a record in one append");
    holds(&*journal, b, &[], "after refused starts").await;
    append(&*journal, &[finished(a)]).await;
    drop(journal);

    let journal = store.open().await;
    taken(journal.append(&[spawned(a, false)]).await, a, "a start after reopening");
    append(&*journal, &[spawned(a, true)]).await;
    assert_eq!(load(&*journal, a).await.len(), 4, "a resumed agent's records");

    let c = AgentId::new();
    let other = if store.shared() { store.open().await } else { journal.clone() };
    let starts = (0..16).map(|i| {
        let journal = if i % 2 == 0 { journal.clone() } else { other.clone() };
        tokio::spawn(async move { journal.append(&[spawned(c, false), message(c, "hi")]).await })
    });
    let mut won = 0;
    for start in starts.collect::<Vec<_>>() {
        match start.await.unwrap() {
            Ok(()) => won += 1,
            refused => taken(refused, c, "a concurrent start"),
        }
    }
    assert_eq!(won, 1, "of concurrent appends starting one agent, how many succeed");
    assert_eq!(load(&*journal, c).await.len(), 2, "records of concurrently started agent");
}

async fn load_from(journal: &dyn Journal, agent: AgentId, from_seq: u64) -> Vec<Record> {
    let records = journal.load_from(agent, from_seq).try_collect().await;
    records.unwrap_or_else(|e| panic!("load_from failed: {e}"))
}

async fn load_back(journal: &dyn Journal, agent: AgentId, before: Option<u64>) -> Vec<Record> {
    let records = journal.load_back(agent, before).try_collect().await;
    records.unwrap_or_else(|e| panic!("load_back failed: {e}"))
}

async fn from_a_sequence<S: JournalStore>(store: &S) {
    let (a, b) = (AgentId::new(), AgentId::new());
    let journal = store.open().await;
    append(&*journal, &[spawned(a, false), note(b, json!(1)), message(a, "one")]).await;
    append(&*journal, &[checkpoint(a, 1), note(b, json!(2)), message(a, "two")]).await;
    // More than a journal is likely to read at once.
    let many: Vec<_> = (0..300).map(|i| note(a, json!(i))).collect();
    append(&*journal, &many).await;
    append(&*journal, &[note(b, json!(3))]).await;

    let all = load(&*journal, a).await;
    let last = all.last().expect("the agent has records").seq;
    let ends = all.iter().take(5).chain(all.iter().skip(5).step_by(60)).map(|r| r.seq);
    let others = load(&*journal, b).await.into_iter().map(|r| r.seq);
    let mut froms: Vec<u64> = ends
        .chain(others)
        .chain([last])
        .flat_map(|seq| [seq.saturating_sub(1), seq, seq.saturating_add(1)])
        .chain([0, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX])
        .collect();
    froms.sort_unstable();
    froms.dedup();
    let check = async |journal: &dyn Journal, when: &str| {
        for &from in &froms {
            let expected: Vec<&Record> = all.iter().filter(|r| r.seq >= from).collect();
            let loaded = load_from(journal, a, from).await;
            assert!(
                loaded.iter().collect::<Vec<_>>() == expected,
                "{when}: load_from({from}) yields what load does from there: {} records, not {}",
                loaded.len(),
                expected.len(),
            );
        }
        for before in froms.iter().copied().map(Some).chain([None]) {
            let below = |r: &&Record| before.is_none_or(|before| r.seq < before);
            let expected: Vec<&Record> = all.iter().filter(below).rev().collect();
            let loaded = load_back(journal, a, before).await;
            assert!(
                loaded.iter().collect::<Vec<_>>() == expected,
                "{when}: load_back({before:?}) yields what load does below it, newest first: {} \
                 records, not {}",
                loaded.len(),
                expected.len(),
            );
        }
    };
    check(&*journal, "after appending").await;
    drop(journal);
    let journal = store.open().await;
    check(&*journal, "after reopening").await;

    let mut back = journal.load_back(a, None);
    let mut above = journal.load_back(a, Some(u64::MAX));
    let mut read = vec![back.try_next().await.unwrap().expect("a record")];
    let newest = above.try_next().await.unwrap().expect("a record");
    append(&*journal, &[note(b, json!(4)), message(a, "three")]).await;
    read.extend(back.try_collect::<Vec<_>>().await.unwrap());
    read.reverse();
    assert!(read == all, "load_back does not yield what is appended while it is read");
    assert_eq!(newest.seq, last, "nor does it when it starts past the end");
    assert_eq!(above.try_collect::<Vec<_>>().await.unwrap().len(), all.len() - 1);
    let new = load_from(&*journal, a, last + 1).await;
    assert_eq!(new.len(), 1, "records after the last one read");
    assert_eq!(json_of(&new[0].event), json_of(&message(a, "three")), "the record after it");
}

/// The sequence of `agent`'s newest record.
async fn newest(journal: &dyn Journal, agent: AgentId) -> u64 {
    load(journal, agent).await.last().expect("the agent has records").seq
}

/// Panics unless `result` refuses a resume of `agent` as stale.
fn stale(result: Result<(), Error>, agent: AgentId, when: &str) {
    match result {
        Err(Error::StaleResume(refused)) if refused == agent => {}
        other => panic!("{when}: expected StaleResume({agent}), got {other:?}"),
    }
}

async fn resumed_agents<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let (a, b, unknown) = (AgentId::new(), AgentId::new(), AgentId::new());
    let mut expected = vec![spawned(a, false), message(a, "hi"), finished(a)];
    append(&*journal, &expected[..2]).await;
    let old = newest(&*journal, a).await;
    append(&*journal, &expected[2..]).await;
    let read = newest(&*journal, a).await;
    append(&*journal, &[note(b, json!("another agent's record is no newer one"))]).await;

    let refused = [
        ("after an older record", a, vec![resumed(a, old), message(a, "more")]),
        ("after a record still to come", a, vec![resumed(a, u64::MAX)]),
        ("after another agent's record", a, vec![resumed(a, newest(&*journal, b).await)]),
        ("of an agent with no records", unknown, vec![resumed(unknown, read)]),
        ("after a record in the same append", a, vec![message(a, "more"), resumed(a, read)]),
        ("twice in one append", a, vec![resumed(a, read), resumed(a, read)]),
    ];
    for (what, agent, events) in refused {
        let batch: Vec<_> = [note(b, json!("refused"))].into_iter().chain(events).collect();
        stale(journal.append(&batch).await, agent, &format!("a resume {what}"));
        holds(&*journal, a, &expected, &format!("after refusing a resume {what}")).await;
    }
    assert_eq!(load(&*journal, b).await.len(), 1, "a refused resume's append keeps no event");
    assert!(load(&*journal, unknown).await.is_empty(), "a refused resume starts no agent");

    let batch = [note(b, json!(1)), resumed(a, read), message(a, "again")];
    append(&*journal, &batch).await;
    append(&*journal, &[finished(a)]).await;
    expected.extend([resumed(a, read), message(a, "again"), finished(a)]);
    holds(&*journal, a, &expected, "after a resume").await;
    drop(journal);

    let journal = store.open().await;
    stale(journal.append(&[resumed(a, read)]).await, a, "a second resume after reopening");
    let read = newest(&*journal, a).await;
    append(&*journal, &[resumed(a, read)]).await;
    expected.push(resumed(a, read));
    holds(&*journal, a, &expected, "after a resume after reopening").await;
}

async fn concurrent_resumes<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let other = if store.shared() { store.open().await } else { journal.clone() };
    for _ in 0..4 {
        let agent = AgentId::new();
        append(&*journal, &[spawned(agent, false), finished(agent)]).await;
        let read = newest(&*journal, agent).await;
        let resumes = (0..16).map(|i| {
            let journal = if i % 2 == 0 { journal.clone() } else { other.clone() };
            let events = [resumed(agent, read), message(agent, "again")];
            tokio::spawn(async move { journal.append(&events).await })
        });
        let mut won = 0;
        for resume in resumes.collect::<Vec<_>>() {
            match resume.await.unwrap() {
                Ok(()) => won += 1,
                refused => stale(refused, agent, "a concurrent resume"),
            }
        }
        assert_eq!(won, 1, "of concurrent resumes after one record, how many succeed");
        assert_eq!(
            load(&*journal, agent).await.len(),
            4,
            "records of a concurrently resumed agent"
        );
    }
}

/// Resumes an agent from what was read of it while the agent finishes.
async fn resume_and_finish<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let other = if store.shared() { store.open().await } else { journal.clone() };
    for round in 0..20 {
        let agent = AgentId::new();
        append(&*journal, &[spawned(agent, false), message(agent, "hi")]).await;
        let read = newest(&*journal, agent).await;
        let finish = tokio::spawn({
            let journal = journal.clone();
            async move { journal.append(&[finished(agent)]).await }
        });
        let resume = tokio::spawn({
            let journal = other.clone();
            async move {
                if round % 2 == 0 {
                    tokio::task::yield_now().await;
                }
                journal.append(&[resumed(agent, read)]).await
            }
        });
        let (finish, resume) = (finish.await.unwrap(), resume.await.unwrap());
        let started = [spawned(agent, false), message(agent, "hi")];
        let end = match (finish, resume) {
            (Ok(()), Ok(())) => vec![resumed(agent, read), finished(agent)],
            // A journal may refuse a resume of an agent that is still running.
            (Ok(()), Err(Error::StaleResume(_))) => vec![finished(agent)],
            (Ok(()), Err(Error::HeldElsewhere(_))) if store.shared() => vec![finished(agent)],
            (Ok(()), Err(Error::Journal(_))) if !store.shared() => vec![finished(agent)],
            // One where the resume takes the agent from the journal that ran it refuses that
            // journal's finish.
            (Err(Error::HeldElsewhere(_)), Ok(())) if store.resume_takes_over() => {
                vec![resumed(agent, read)]
            }
            other => panic!("an agent that finishes while it is resumed: {other:?}"),
        };
        let expected: Vec<_> = started.into_iter().chain(end).collect();
        holds(&*journal, agent, &expected, "a resume is never journaled after the finish").await;
    }
}

/// A start of `agent`, a root agent or a sub-agent, in a run of `lifetime`.
fn start(agent: AgentId, resumed: bool, sub_agent: bool, lifetime: Option<Lifetime>) -> Arc<Event> {
    let root = Lineage::root();
    event(AgentSpawned {
        agent,
        lineage: if sub_agent { root.child(AgentId::new()) } else { root },
        policy: "conformance".into(),
        name: None,
        resumed,
        after: None,
        tool_use: None,
        lifetime,
    })
}

/// Checks that `agents_with_work_left` lists, of `agents`, those whose last run `journal` says has
/// work left and that `detached` says ran under the runtime. Returns how each stands.
async fn agree(
    journal: &dyn Journal,
    agents: &[(AgentId, bool)],
    when: &str,
) -> Vec<Option<LastRun>> {
    let mut runs = Vec::new();
    let mut left = Vec::new();
    for (agent, detached) in agents {
        let run = journal.last_run(*agent).await;
        let run = run.unwrap_or_else(|e| panic!("{when}: last_run failed: {e}"));
        if *detached && run.as_ref().is_some_and(LastRun::has_work_left) {
            left.push(*agent);
        }
        runs.push(run);
    }
    let listed: Result<Vec<AgentId>, Error> = journal.agents_with_work_left().try_collect().await;
    let listed = listed.unwrap_or_else(|e| panic!("{when}: agents_with_work_left failed: {e}"));
    assert_eq!(listed, left, "{when}: agents_with_work_left and last_run agree: {runs:?}");
    runs
}

async fn last_runs<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    assert_eq!(journal.last_run(AgentId::new()).await.unwrap(), None, "an unknown agent");

    let failure = |kind: Option<ErrorKind>| RunFailure { error: "it failed".into(), kind };
    let said = Arc::new(Message::assistant("said"));
    let end = |agent, end: &RunEnd| {
        let (message, cause, failure) = match end {
            RunEnd::Done(message) => (Some(message.clone()), None, None),
            RunEnd::Stopped(cause) => {
                (None, Some(*cause), Some(failure(Some(ErrorKind::Cancelled))))
            }
            RunEnd::Failed(failure) | RunEnd::Lost(failure) => (None, None, Some(failure.clone())),
        };
        event(AgentFinished {
            agent,
            message,
            error: failure.as_ref().map(|failure| failure.error.clone()),
            error_kind: failure.and_then(|failure| failure.kind),
            cancel_cause: cause,
        })
    };
    let over = [
        RunEnd::Done(said.clone()),
        RunEnd::Failed(failure(None)),
        RunEnd::Failed(failure(Some(ErrorKind::Other))),
        RunEnd::Failed(failure(Some(ErrorKind::Interrupted))),
        RunEnd::Failed(failure(Some(ErrorKind::Custom("conformance.kind".into())))),
    ];
    // A journal that fails a run and a policy that returns `Error::Journal` leave the same.
    let cut_short = [
        RunEnd::Lost(failure(Some(ErrorKind::Journal))),
        RunEnd::Stopped(CancelCause::ShutDown),
        RunEnd::Stopped(CancelCause::Cancelled),
        RunEnd::Stopped(CancelCause::ParentFinished),
    ];
    let lifetimes = [
        (false, Some(Lifetime::Detached), true),
        (true, Some(Lifetime::Detached), true),
        (true, Some(Lifetime::Agent), false),
        (true, Some(Lifetime::Call), false),
        // Journaled before lifetimes were.
        (false, None, true),
        (true, None, false),
    ];

    let mut agents = Vec::new();
    for at_once in [false, true] {
        for (sub_agent, lifetime, detached) in lifetimes {
            for end_of in over.iter().chain(&cut_short).map(Some).chain([None]) {
                let agent = AgentId::new();
                let mut events = vec![start(agent, false, sub_agent, lifetime)];
                events.extend([message(agent, "hi"), checkpoint(agent, 1), note(agent, json!(1))]);
                events.extend(end_of.map(|of| end(agent, of)));
                match at_once {
                    true => append(&*journal, &events).await,
                    false => {
                        for event in events {
                            append(&*journal, &[event]).await;
                            let run = journal.last_run(agent).await.unwrap();
                            assert!(run.is_some(), "an agent that was started has run");
                        }
                    }
                }
                agents.push((
                    agent,
                    detached,
                    end_of.cloned().map_or(LastRun::Open, LastRun::Ended),
                ));
            }
        }
    }
    // More than a journal is likely to read at once.
    let long = AgentId::new();
    let many: Vec<_> = (0..300).map(|i| note(long, json!(i))).collect();
    append(&*journal, &[start(long, false, false, Some(Lifetime::Detached))]).await;
    append(&*journal, &many).await;
    agents.push((long, true, LastRun::Open));
    // A start that could not be journaled leaves its end alone, unless the journal refuses that.
    let lone = AgentId::new();
    match journal.append(&[end(lone, &cut_short[0])]).await {
        Ok(()) | Err(Error::Journal(_)) => {}
        other => panic!("an end with no start: {other:?}"),
    }

    let (ids, expected): (Vec<_>, Vec<_>) = agents
        .iter()
        .map(|(agent, detached, run)| ((*agent, *detached), Some(run.clone())))
        .unzip();
    let with_lone: Vec<_> = ids.iter().copied().chain([(lone, true)]).collect();
    let check = async |journal: &dyn Journal, expected: &[Option<LastRun>], when: &str| {
        let runs = agree(journal, &with_lone, when).await;
        assert_eq!(runs[..ids.len()], *expected, "{when}: how each agent's last run stands");
        assert_eq!(runs[ids.len()], None, "{when}: an agent with an end and no start never ran");
    };
    check(&*journal, &expected, "after appending").await;
    drop(journal);
    let journal = store.open().await;
    check(&*journal, &expected, "after reopening").await;

    // Each goes on, whatever its last run was, and then has work left again.
    for (agent, detached) in &ids {
        let lifetime = if *detached { Lifetime::Detached } else { Lifetime::Call };
        append(&*journal, &[start(*agent, true, true, Some(lifetime))]).await;
    }
    let open = vec![Some(LastRun::Open); ids.len()];
    check(&*journal, &open, "after resuming each").await;

    // An agent that was cut short is finished again by whoever gives it up.
    for (agent, _) in &ids {
        append(&*journal, &[end(*agent, &cut_short[1])]).await;
    }
    let stopped = vec![Some(LastRun::Ended(cut_short[1].clone())); ids.len()];
    check(&*journal, &stopped, "after stopping each").await;
    for (agent, _) in &ids {
        append(&*journal, &[end(*agent, &over[2])]).await;
    }
    let given_up = vec![Some(LastRun::Ended(over[2].clone())); ids.len()];
    check(&*journal, &given_up, "after giving each up").await;

    // What a run is under is its last start's to say, and not the agent's first.
    let (now_detached, now_called) = (AgentId::new(), AgentId::new());
    for (agent, first, last) in [
        (now_detached, Lifetime::Call, Lifetime::Detached),
        (now_called, Lifetime::Detached, Lifetime::Call),
    ] {
        append(&*journal, &[start(agent, false, true, Some(first)), end(agent, &over[0])]).await;
        append(&*journal, &[start(agent, true, true, Some(last))]).await;
    }
    agree(&*journal, &[(now_detached, true), (now_called, false)], "after another lifetime").await;
}

async fn resume<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let (a, b) = (AgentId::new(), AgentId::new());
    let loaded = async |journal: &S::Journal, agent| -> Vec<Value> {
        let records: Vec<Record> = journal.load_resume(agent).try_collect().await.unwrap();
        records.iter().map(|r| json_of(&r.event)).collect()
    };
    let start = [spawned(a, false), message(a, "one")];
    append(&*journal, &start).await;
    append(&*journal, &[spawned(b, false), message(b, "b")]).await;
    let expected: Vec<Value> = start.iter().map(|e| json_of(e)).collect();
    assert_eq!(loaded(&journal, a).await, expected, "without a checkpoint, every record");
    append(&*journal, &[checkpoint(a, 1), message(a, "two")]).await;
    append(&*journal, &[checkpoint(b, 1)]).await;
    let latest = [checkpoint(a, 999), message(a, "three")];
    append(&*journal, &latest).await;
    append(&*journal, &[message(b, "later")]).await;
    let expected: Vec<Value> = latest.iter().map(|e| json_of(e)).collect();
    assert_eq!(loaded(&journal, a).await, expected, "from the newest checkpoint, of any version");
    drop(journal);
    let journal = store.open().await;
    assert_eq!(loaded(&journal, a).await, expected, "after reopening");
    assert_eq!(load(&*journal, a).await.len(), 6, "load still returns every record");
}

/// The batches `agent`'s records came from: each record is a note `[batch, index, size]`. Panics
/// unless each batch is whole, in order and in one piece.
async fn batches(journal: &dyn Journal, agent: AgentId) -> Vec<u64> {
    let records = load(journal, agent).await;
    let entry = |record: &Record| match &*record.event {
        Event::Custom(note) => serde_json::from_value::<[u64; 3]>(note.data.clone()).unwrap(),
        other => panic!("not a note: {other:?}"),
    };
    let entries: Vec<[u64; 3]> = records.iter().map(entry).collect();
    let mut found = Vec::new();
    let mut rest = &entries[..];
    while let Some([batch, _, size]) = rest.first().copied() {
        let whole: Vec<[u64; 3]> = (0..size).map(|index| [batch, index, size]).collect();
        assert!(rest.starts_with(&whole), "batch {batch} of {size} is not whole: {entries:?}");
        found.push(batch);
        rest = &rest[whole.len()..];
    }
    found
}

fn batch(agent: AgentId, number: u64, size: u64) -> Vec<Arc<Event>> {
    (0..size).map(|index| note(agent, json!([number, index, size]))).collect()
}

async fn concurrent<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let other = if store.shared() { store.open().await } else { journal.clone() };
    let ids: Vec<AgentId> = (0..8).map(|_| AgentId::new()).collect();
    let writers: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, &agent)| {
            let journal = if i % 2 == 0 { journal.clone() } else { other.clone() };
            tokio::spawn(async move {
                for number in 0..10 {
                    append(&*journal, &batch(agent, number, 1 + number % 3)).await;
                    let seen = batches(&*journal, agent).await;
                    assert_eq!(
                        seen.len() as u64,
                        number + 1,
                        "an append is visible once it returns"
                    );
                }
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap();
    }
    drop((journal, other));
    let journal = store.open().await;
    let mut seqs = HashMap::new();
    for agent in ids {
        assert_eq!(batches(&*journal, agent).await, (0..10).collect::<Vec<_>>());
        for record in load(&*journal, agent).await {
            assert!(seqs.insert(record.seq, agent).is_none(), "sequence {} repeats", record.seq);
        }
    }
}

/// Drops appends after polling them a growing number of times.
async fn dropped<S: JournalStore>(store: &S) {
    let journal = store.open().await;
    let agent = AgentId::new();
    let mut returned = Vec::new();
    for number in 0..40 {
        let events = batch(agent, number, 3);
        let mut appending = Box::pin(journal.append(&events));
        for _ in 0..number / 4 {
            if let Some(result) = (&mut appending).now_or_never() {
                result.unwrap_or_else(|e| panic!("append failed: {e}"));
                returned.push(number);
                // A finished future must not be polled again.
                break;
            }
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
    }
    let last = [note(agent, json!([40, 0, 1]))];
    append(&*journal, &last).await;
    let found = batches(&*journal, agent).await;
    assert!(
        returned.iter().all(|number| found.contains(number)),
        "an append that returned is kept"
    );
    assert!(found.contains(&40), "the journal still works");
    drop(journal);
    let journal = store.open().await;
    assert_eq!(batches(&*journal, agent).await, found, "after reopening");
}

async fn seqs(journal: &dyn JournalRead, from: u64) -> Vec<u64> {
    let records = journal.scan(from).map_ok(|record| record.seq);
    records.try_collect().await.unwrap_or_else(|e| panic!("scan failed: {e}"))
}

async fn scan<S: JournalStore>(store: &S)
where
    S::Journal: JournalRead,
{
    let journal = store.open().await;
    assert!(matches!(*journal.head().borrow(), Ok(None)), "an empty journal has no head");
    assert!(seqs(&*journal, 0).await.is_empty(), "scanning an empty journal");
    let (a, b) = (AgentId::new(), AgentId::new());
    for number in 0..50 {
        append(&*journal, &[note(a, json!(number)), note(b, json!(number))]).await;
    }
    let all = seqs(&*journal, 0).await;
    assert_eq!(all.len(), 100, "every agent's records");
    assert!(all.windows(2).all(|pair| pair[0] < pair[1]), "in ascending order: {all:?}");
    let head = journal.head().borrow().clone().unwrap();
    assert_eq!(head, all.last().copied(), "the head is the last sequence appended");
    assert_eq!(seqs(&*journal, all[70]).await, all[70..], "a scan includes its first sequence");
    assert!(seqs(&*journal, all[99] + 1).await.is_empty(), "past the head");
    assert!(seqs(&*journal, u64::MAX).await.is_empty(), "at the largest sequence");

    let mut running = journal.scan(0);
    running.next().await.unwrap().unwrap();
    append(&*journal, &[note(a, json!("later"))]).await;
    let rest: Vec<Record> = running.try_collect().await.unwrap();
    assert_eq!(rest.len(), 99, "a scan ends at the head it started with");
    drop(journal);
    let journal = store.open().await;
    assert!(journal.head().borrow().clone().unwrap() > head, "the head after reopening");
    assert_eq!(seqs(&*journal, 0).await.len(), 101, "after reopening");
}

async fn tail<S: JournalStore>(store: &S)
where
    S::Journal: JournalRead,
{
    let journal = store.open().await;
    let writer = if store.shared() { store.open().await } else { journal.clone() };
    let agent = AgentId::new();
    append(&*writer, &[note(agent, json!(0))]).await;
    let cancel = CancellationToken::new();
    let mut tail = journal.tail(0, cancel.clone());
    let appends = async {
        for number in 1..100 {
            append(&*writer, &[note(agent, json!(number))]).await;
        }
    };
    let reads = async {
        for number in 0..100 {
            let record = tail.next().await.unwrap().unwrap();
            let Event::Custom(note) = &*record.event else { panic!("{record:?}") };
            assert_eq!(note.data, json!(number), "a tail yields every record once, in order");
        }
    };
    futures::join!(appends, reads);
    assert!(tail.next().now_or_never().is_none(), "a tail waits at the head");
    cancel.cancel();
    assert!(matches!(tail.next().await, Some(Err(Error::Cancelled))), "a cancelled tail says so");
    assert!(tail.next().await.is_none(), "a cancelled tail ends");
}
