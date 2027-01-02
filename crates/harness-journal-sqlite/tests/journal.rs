use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::ConsumerCursors;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::LastRun;
use harness_core::Record;
use harness_core::event::AgentFinished;
use harness_journal_sqlite::SqliteJournal;
use tokio_util::sync::CancellationToken;

fn event(agent: AgentId) -> Arc<Event> {
    let message = Arc::new(harness_core::Message::user("hi"));
    Arc::new(Event::from(harness_core::event::MessageAppended {
        agent,
        message,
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
fn spawned(agent: AgentId) -> Arc<Event> {
    spawn_event(agent, false)
}
fn resumed(agent: AgentId) -> Arc<Event> {
    spawn_event(agent, true)
}
fn spawn_event(agent: AgentId, resumed: bool) -> Arc<Event> {
    spawn_event_after(agent, resumed, None)
}
fn spawn_event_after(agent: AgentId, resumed: bool, after: Option<u64>) -> Arc<Event> {
    Arc::new(Event::from(harness_core::event::AgentSpawned {
        agent,
        lineage: harness_core::Lineage::root(),
        policy: "test".into(),
        name: None,
        resumed,
        after,
        tool_use: None,
        lifetime: None,
    }))
}
async fn open(path: &std::path::Path) -> SqliteJournal {
    SqliteJournal::open(path, Duration::from_millis(10), Duration::from_secs(5)).await.unwrap()
}
async fn next(tail: &mut BoxStream<'_, Result<Record, Error>>) -> Record {
    tokio::time::timeout(Duration::from_secs(3), tail.next()).await.unwrap().unwrap().unwrap()
}

#[tokio::test]
async fn scan_is_inclusive_committed_finite_and_compatible_with_agent_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    assert_eq!(db.head().borrow().as_ref().unwrap(), &None);
    let a = AgentId::new();
    let b = AgentId::new();
    db.append(&[event(a), event(b), event(a)]).await.unwrap();
    assert_eq!(db.head().borrow().as_ref().unwrap(), &Some(3));
    let mut scan = db.scan(2);
    assert_eq!(scan.next().await.unwrap().unwrap().seq, 2);
    db.append(&[event(a)]).await.unwrap();
    assert_eq!(scan.next().await.unwrap().unwrap().seq, 3);
    assert!(scan.next().await.is_none(), "finite snapshot does not chase new appends");
    let records: Vec<_> = db.load(a).try_collect().await.unwrap();
    assert_eq!(records.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 3, 4]);
    assert_eq!(db.agents().try_collect::<Vec<_>>().await.unwrap(), [a, b]);
}

struct CommitAtReplayEnd {
    db: SqliteJournal,
    injected: std::sync::atomic::AtomicBool,
}
#[async_trait]
impl Journal for CommitAtReplayEnd {
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        self.db.append(events).await
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.db.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>> {
        self.db.agents()
    }
}
impl JournalRead for CommitAtReplayEnd {
    fn scan(&self, from: u64) -> BoxStream<'static, Result<Record, Error>> {
        let mut scan = self.db.scan(from);
        let inject = !self.injected.swap(true, std::sync::atomic::Ordering::SeqCst);
        let db = self.db.clone();
        Box::pin(async_stream::try_stream! {
            while let Some(record) = scan.next().await { yield record?; }
            if inject { db.append(&[event(AgentId::new())]).await?; }
        })
    }
    fn head(&self) -> tokio::sync::watch::Receiver<Result<Option<u64>, Error>> {
        self.db.head()
    }
}

#[tokio::test]
async fn no_gap_when_commit_lands_between_replay_and_wait_including_empty_first_poll() {
    for seeded in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir.path().join("journal.db")).await;
        if seeded {
            db.append(&[event(AgentId::new())]).await.unwrap();
        }
        let reader = CommitAtReplayEnd { db, injected: std::sync::atomic::AtomicBool::new(false) };
        let cancel = CancellationToken::new();
        let mut tail = reader.tail(0, cancel.clone());
        if seeded {
            assert_eq!(next(&mut tail).await.seq, 1);
        }
        assert_eq!(next(&mut tail).await.seq, if seeded { 2 } else { 1 });
        cancel.cancel();
        assert!(matches!(tail.next().await, Some(Err(Error::Cancelled))));
        assert!(tail.next().await.is_none());
    }
}

#[tokio::test]
async fn slow_consumer_recovers_coalesced_commits_across_pages_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let writer = open(&dir.path().join("journal.db")).await;
    let mut tail = db.tail(0, CancellationToken::new());
    writer.append(&[event(AgentId::new())]).await.unwrap();
    assert_eq!(next(&mut tail).await.seq, 1);
    for _ in 0..4 {
        writer.append(&(0..40).map(|_| event(AgentId::new())).collect::<Vec<_>>()).await.unwrap();
    }
    for seq in 2..=161 {
        assert_eq!(next(&mut tail).await.seq, seq);
    }
}

#[tokio::test]
async fn cancelled_or_dropped_follow_releases_wait_and_receiver() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let cancel = CancellationToken::new();
    let mut tail = db.tail(0, cancel.clone());
    assert!(tokio::time::timeout(Duration::from_millis(20), tail.next()).await.is_err());
    cancel.cancel();
    assert!(matches!(tail.next().await, Some(Err(Error::Cancelled))));
    drop(tail);
    let mut head = db.head();
    drop(db);
    tokio::time::timeout(Duration::from_secs(2), async { while head.changed().await.is_ok() {} })
        .await
        .unwrap();
}

/// Nothing lands after an agent's `AgentFinished`, and a read finds every append polled before it.
#[tokio::test(flavor = "multi_thread")]
async fn appends_land_in_the_order_they_are_first_polled_also_when_dropped() {
    // Appends that race for the connection can happen to land in order once.
    for _ in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let db = open(&path).await;
        // Keeps every append waiting until all have been polled.
        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let agents: Vec<_> = (0..100).map(|_| AgentId::new()).collect();
        // A task that has used up its budget is put off by whatever it waits for.
        while tokio::task::consume_budget().now_or_never().is_some() {}
        for agent in &agents {
            assert!(db.append(&[event(*agent)]).now_or_never().is_none());
        }
        assert!(db.append(&[finished(agents[0])]).now_or_never().is_none());
        other.execute_batch("COMMIT").unwrap();
        let records: Vec<_> = db.scan(0).try_collect().await.unwrap();
        let landed: Vec<_> = records.iter().filter_map(|record| record.event.agent()).collect();
        assert_eq!(landed, [&agents[..], &agents[..1]].concat());
    }
}

#[tokio::test]
async fn concurrent_writers_and_cursor_advances_are_atomic_and_monotonic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let a = open(&path).await;
    let b = open(&path).await;
    let id_a = AgentId::new();
    let id_b = AgentId::new();
    let (x, y) = tokio::join!(
        async {
            for _ in 0..20 {
                a.append(&[event(id_a), event(id_a)]).await?;
            }
            Ok::<_, Error>(())
        },
        async {
            for _ in 0..20 {
                b.append(&[event(id_b), event(id_b)]).await?;
            }
            Ok::<_, Error>(())
        }
    );
    x.unwrap();
    y.unwrap();
    let rows = a.scan(0).try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(rows.iter().map(|r| r.seq).collect::<Vec<_>>(), (1..=80).collect::<Vec<_>>());
    for pair in rows.chunks(2) {
        assert_eq!(pair[0].event.agent(), pair[1].event.agent());
    }
    let (x, y) = tokio::join!(a.advance_cursor("index", 70), b.advance_cursor("index", 50));
    x.unwrap();
    y.unwrap();
    assert_eq!(a.cursor("index").await.unwrap(), Some(70));
    assert_eq!(b.advance_cursor("index", 4).await.unwrap(), 70);
    assert_eq!(b.advance_cursor("export", 2).await.unwrap(), 2);
    assert_eq!(a.cursor("index").await.unwrap(), Some(70));
    assert!(a.advance_cursor("index", 82).await.is_err());
    drop(a);
    drop(b);
    let reopened = open(&path).await;
    assert_eq!(reopened.cursor("index").await.unwrap(), Some(70));
    reopened.append(&[event(id_a)]).await.unwrap();
    assert_eq!(reopened.scan(81).try_collect::<Vec<_>>().await.unwrap()[0].seq, 81);
}

#[tokio::test]
async fn failed_batch_rolls_back_and_uncommitted_rows_are_invisible() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let id = AgentId::new();
    db.append(&[event(id)]).await.unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("CREATE TRIGGER fail_third BEFORE INSERT ON harness_records WHEN (SELECT COUNT(*) FROM harness_records)>=2 BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(db.append(&[event(id), event(id)]).await.is_err());
    assert_eq!(db.scan(0).try_collect::<Vec<_>>().await.unwrap().len(), 1);
    assert_eq!(db.head().borrow().as_ref().unwrap(), &Some(1));
    raw.execute_batch("DROP TRIGGER fail_third; BEGIN IMMEDIATE; INSERT INTO harness_records(agent,ts_millis,event) SELECT agent,ts_millis,event FROM harness_records LIMIT 1;").unwrap();
    assert_eq!(db.scan(0).try_collect::<Vec<_>>().await.unwrap().len(), 1);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(db.head().borrow().as_ref().unwrap(), &Some(1));
    raw.execute_batch("ROLLBACK").unwrap();
    db.append(&[event(id)]).await.unwrap();
    assert_eq!(db.scan(0).try_collect::<Vec<_>>().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_locked_database_fails_an_append_after_the_busy_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let busy_timeout = Duration::from_millis(100);
    let db = SqliteJournal::open(&path, Duration::from_millis(10), busy_timeout).await.unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    assert!(db.append(&[event(AgentId::new())]).await.is_err());
    let waited = started.elapsed();
    assert!(waited >= busy_timeout && waited < Duration::from_secs(2), "{waited:?}");
    raw.execute_batch("ROLLBACK").unwrap();
    db.append(&[event(AgentId::new())]).await.unwrap();
    let too_long = Duration::from_millis(i32::MAX as u64 + 1);
    assert!(SqliteJournal::open(&path, Duration::from_millis(10), too_long).await.is_err());
}

#[tokio::test]
async fn consumer_commits_before_ack_and_replays_idempotently_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    assert_eq!(db.cursor("memory").await.unwrap(), None);
    assert_eq!(db.advance_cursor("empty", 0).await.unwrap(), 0);
    assert!(db.advance_cursor("empty", 1).await.is_err());
    db.append(&[event(AgentId::new()), event(AgentId::new())]).await.unwrap();
    let row =
        db.scan(db.cursor("memory").await.unwrap().unwrap_or(0)).next().await.unwrap().unwrap();
    let failed_processing: Result<(), &str> = Err("downstream unavailable");
    assert!(failed_processing.is_err());
    assert_eq!(db.cursor("memory").await.unwrap(), None, "reading/failed processing does not ack");
    let output_path = dir.path().join("derived.db");
    {
        let derived = rusqlite::Connection::open(&output_path).unwrap();
        derived.execute_batch("CREATE TABLE derived(seq INTEGER PRIMARY KEY)").unwrap();
        derived.execute("INSERT OR IGNORE INTO derived VALUES (?1)", [row.seq]).unwrap();
    }
    // Crash boundary: downstream committed but its cursor was never advanced.
    drop(db);
    let db = open(&path).await;
    let row =
        db.scan(db.cursor("memory").await.unwrap().unwrap_or(0)).next().await.unwrap().unwrap();
    assert_eq!(row.seq, 1);
    let derived = rusqlite::Connection::open(output_path).unwrap();
    derived.execute("INSERT OR IGNORE INTO derived VALUES (?1)", [row.seq]).unwrap();
    assert_eq!(
        derived.query_row("SELECT COUNT(*) FROM derived", [], |r| r.get::<_, u64>(0)).unwrap(),
        1
    );
    db.advance_cursor("memory", row.seq + 1).await.unwrap();
    drop(db);
    let db = open(&path).await;
    assert_eq!(
        db.scan(db.cursor("memory").await.unwrap().unwrap()).next().await.unwrap().unwrap().seq,
        2
    );
}

#[tokio::test]
async fn child_process_writer() {
    let Some(path) = std::env::var_os("HARNESS_SQLITE_CHILD_DB") else { return };
    let db = open(std::path::Path::new(&path)).await;
    db.append(&[event(AgentId::new())]).await.unwrap();
    db.advance_cursor("child", 2).await.unwrap();
    // Exit without destructors after acknowledged durable writes.
    std::process::exit(0);
}

#[tokio::test]
async fn child_process_crashes_holding_an_agent() {
    let Some(path) = std::env::var_os("HARNESS_SQLITE_CRASH_DB") else { return };
    let agent = std::env::var("HARNESS_SQLITE_CRASH_AGENT").unwrap().parse().unwrap();
    let db = open(std::path::Path::new(&path)).await;
    db.append(&[spawned(agent)]).await.unwrap();
    // Exit without destructors, as a crash would, while holding the agent.
    std::process::exit(0);
}

/// Reads the newest record of each agent of the database `HARNESS_SQLITE_RACE_DB`, waits for the
/// go-ahead, then resumes them all, and writes how many it got to `HARNESS_SQLITE_RACE_OUT`.
#[tokio::test]
async fn child_process_resumes_every_agent() {
    let Some(path) = std::env::var_os("HARNESS_SQLITE_RACE_DB") else { return };
    let path = std::path::PathBuf::from(path);
    let out = std::path::PathBuf::from(std::env::var_os("HARNESS_SQLITE_RACE_OUT").unwrap());
    let db = open(&path).await;
    let mut read = Vec::new();
    for agent in db.agents().try_collect::<Vec<_>>().await.unwrap() {
        let records: Vec<Record> = db.load_resume(agent).try_collect().await.unwrap();
        read.push((agent, records.last().unwrap().seq));
    }
    std::fs::write(out.with_extension("ready"), "").unwrap();
    while !path.with_extension("go").exists() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let mut won = 0;
    for (agent, after) in read {
        match db.append(&[spawn_event_after(agent, true, Some(after)), event(agent)]).await {
            Ok(()) => won += 1,
            Err(Error::StaleResume(refused)) => assert_eq!(refused, agent),
            Err(e) => panic!("got: {e:?}"),
        }
    }
    std::fs::write(out, format!("{won}")).unwrap();
}

#[tokio::test]
async fn of_two_processes_resuming_one_agent_exactly_one_does() {
    const AGENTS: usize = 25;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let agents: Vec<AgentId> = (0..AGENTS).map(|_| AgentId::new()).collect();
    let runs: Vec<_> = agents.iter().flat_map(|a| [spawned(*a), finished(*a)]).collect();
    db.append(&runs).await.unwrap();

    let outs = [dir.path().join("first.out"), dir.path().join("second.out")];
    let children: Vec<_> = outs
        .iter()
        .map(|out| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "child_process_resumes_every_agent", "--nocapture"])
                .env("HARNESS_SQLITE_RACE_DB", &path)
                .env("HARNESS_SQLITE_RACE_OUT", out)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    let ready = async {
        while !outs.iter().all(|out| out.with_extension("ready").exists()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let ready = tokio::time::timeout(Duration::from_secs(60), ready).await;
    std::fs::write(path.with_extension("go"), "").unwrap();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    ready.expect("both processes read the agents before either resumes one");

    let won = outs.map(|out| std::fs::read_to_string(out).unwrap().parse::<usize>().unwrap());
    assert_eq!(won[0] + won[1], AGENTS, "each agent is resumed once: {won:?}");
    for agent in agents {
        let records: Vec<Record> = db.load(agent).try_collect().await.unwrap();
        let expected = ["agent_spawned", "agent_finished", "agent_spawned", "message_appended"];
        assert_eq!(tags(&records), expected);
    }
}

/// The owners `harness_running` names, sorted.
fn owners_running(path: &std::path::Path) -> Vec<String> {
    let db = rusqlite::Connection::open(path).unwrap();
    let mut query = db.prepare("SELECT owner FROM harness_running ORDER BY owner").unwrap();
    query.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
}

#[tokio::test]
async fn a_dead_owners_rows_are_removed_and_finishing_alone_takes_no_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let dropped = open(&path).await;
    let orphan = AgentId::new();
    dropped.append(&[spawned(orphan), spawned(AgentId::new())]).await.unwrap();
    assert_eq!(owners_running(&path).len(), 2);
    drop(dropped);

    let owner_files = || dir.path().join("journal.db-owners").read_dir().unwrap().count();
    let before = owner_files();
    let finishing = open(&path).await;
    finishing.append(&[finished(orphan)]).await.unwrap();
    assert_eq!(owner_files(), before, "a journal that only finishes takes no owner file");
    assert_eq!(owners_running(&path).len(), 2, "a journal that only finishes changes no claims");

    let spawning = open(&path).await;
    spawning.append(&[spawned(AgentId::new())]).await.unwrap();
    assert_eq!(owners_running(&path).len(), 1, "taking an owner id removes dead owners' rows");
}

#[tokio::test]
async fn an_owner_that_is_not_an_owner_id_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let agent = AgentId::new();
    let victim = dir.path().join("victim.lock");
    std::fs::write(&victim, "").unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO harness_running(agent, owner) VALUES (?1, '../victim')",
            [agent.to_string()],
        )
        .unwrap();
    let err = db.append(&[spawned(agent)]).await.unwrap_err();
    assert!(matches!(&err, Error::Journal(m) if m.contains("not an owner id")), "got: {err:?}");
    assert!(victim.exists(), "the value is never used as a path");
    db.append(&[spawned(AgentId::new())]).await.unwrap();
}

#[tokio::test]
async fn a_crashed_process_releases_its_agents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let agent = AgentId::new();
    let exe = std::env::current_exe().unwrap();
    let childpath = path.clone();
    let status = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args(["--exact", "child_process_crashes_holding_an_agent", "--nocapture"])
            .env("HARNESS_SQLITE_CRASH_DB", childpath)
            .env("HARNESS_SQLITE_CRASH_AGENT", agent.to_string())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(status.success());
    assert_eq!(db.load(agent).try_collect::<Vec<_>>().await.unwrap().len(), 1);
    let err = db.append(&[spawned(agent)]).await.unwrap_err();
    assert!(matches!(err, Error::AlreadyJournaled(a) if a == agent), "got: {err:?}");
    db.append(&[resumed(agent)]).await.unwrap();
    assert!(db.append(&[resumed(agent)]).await.is_err(), "now this journal holds it");
}

#[tokio::test]
async fn external_process_commit_is_followed_and_its_cursor_survives_exit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let mut tail = db.tail(0, CancellationToken::new());
    assert!(tokio::time::timeout(Duration::from_millis(20), tail.next()).await.is_err());
    let exe = std::env::current_exe().unwrap();
    let childpath = path.clone();
    let status = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args(["--exact", "child_process_writer", "--nocapture"])
            .env("HARNESS_SQLITE_CHILD_DB", childpath)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(status.success());
    assert_eq!(next(&mut tail).await.seq, 1);
    assert_eq!(db.cursor("child").await.unwrap(), Some(2));
}

#[tokio::test]
async fn following_reports_backend_failure_instead_of_waiting_forever() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let mut tail = db.tail(0, CancellationToken::new());
    assert!(tokio::time::timeout(Duration::from_millis(20), tail.next()).await.is_err());
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(
            "INSERT INTO sqlite_sequence(name, seq) VALUES ('harness_records', 'corrupt')",
        )
        .unwrap();
    let failure = tokio::time::timeout(Duration::from_secs(2), tail.next()).await.unwrap();
    assert!(matches!(failure, Some(Err(Error::Journal(_)))));
    assert!(tail.next().await.is_none());
}

struct Answer;
#[async_trait]
impl harness_core::Policy for Answer {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Answer".into()
    }

    async fn run(
        &self,
        session: &mut harness_core::Session,
    ) -> Result<Arc<harness_core::Message>, Error> {
        let answered = session.history().last().filter(|m| m.role == harness_core::Role::Assistant);
        if let Some(answer) = answered {
            return Ok(answer.clone());
        }
        let request = session.build_request().await?;
        Ok(session.step(request, NonZeroUsize::new(16).unwrap()).await?.message)
    }
}

#[tokio::test]
async fn runtime_resume_and_trait_objects_work_with_sqlite() {
    use harness_core::Agent;
    use harness_core::Harness;
    use harness_testing::ScriptedProvider;
    use harness_testing::Step;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let id = {
        let journal: Arc<dyn Journal> = Arc::new(open(&path).await);
        let harness = Harness::builder(journal).build();
        let agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![Step::text("answer")])),
            Arc::new(Answer),
        );
        let handle = harness.spawn(agent).prompt("question").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "answer");
        let id = handle.id();
        harness.shutdown().await;
        id
    };
    let db = Arc::new(open(&path).await);
    let reader: Arc<dyn JournalRead> = db.clone();
    let cursors: Arc<dyn ConsumerCursors> = db.clone();
    assert!(!reader.scan(0).try_collect::<Vec<_>>().await.unwrap().is_empty());
    assert_eq!(cursors.advance_cursor("reader", 0).await.unwrap(), 0);
    let harness = Harness::builder(db).build();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let resumed =
        harness.resume(id, Agent::new(provider.clone(), Arc::new(Answer))).execute().await.unwrap();
    assert_eq!(resumed.join().await.unwrap().text(), "answer");
    assert_eq!(provider.calls(), 0);
    harness.shutdown().await;
}

#[tokio::test]
async fn sequence_gaps_and_invalid_cursor_updates_preserve_progress() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    db.append(&[event(AgentId::new())]).await.unwrap();
    // Simulate a database that has reserved sequence positions without corresponding records.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE sqlite_sequence SET seq=10 WHERE name='harness_records'", [])
        .unwrap();
    db.append(&[event(AgentId::new())]).await.unwrap();
    let reader: &dyn JournalRead = &db;
    let mut tail = reader.tail(2, CancellationToken::new());
    assert_eq!(next(&mut tail).await.seq, 11);
    assert_eq!(db.advance_cursor("index", 12).await.unwrap(), 12);
    assert_eq!(db.advance_cursor("index", 12).await.unwrap(), 12);
    assert!(db.advance_cursor("index", 13).await.is_err());
    assert_eq!(db.cursor("index").await.unwrap(), Some(12));
    assert!(db.cursor("").await.is_err());
}

#[tokio::test]
async fn unknown_custom_durable_events_round_trip_without_losing_payload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let event_json = serde_json::json!({"event":"external_custom_durable_v1","agent":AgentId::new(),"payload":{"version":1,"items":["a","b"]}});
    let record: Record =
        serde_json::from_value(serde_json::json!({"seq":0,"ts_millis":0,"event":event_json}))
            .unwrap();
    db.append(&[record.event]).await.unwrap();
    drop(db);
    let reopened = open(&path).await;
    let saved = reopened.scan(0).next().await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(saved.event.as_ref()).unwrap(), event_json);
    assert!(matches!(*saved.event, Event::Unknown(_)));
}

struct CheckpointContext;
#[async_trait]
impl harness_core::Policy for CheckpointContext {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "CheckpointContext".into()
    }

    async fn run(
        &self,
        session: &mut harness_core::Session,
    ) -> Result<Arc<harness_core::Message>, Error> {
        use harness_core::Message;
        assert_eq!(session.cx().turn(), 2);
        let context = vec![
            session.history()[0].clone(),
            Arc::new(Message::user("summary")),
            session.history()[session.history().len() - 2].clone(),
            session.history().last().unwrap().clone(),
        ];
        session.checkpoint_context(context).await?;
        Ok(session.history().last().unwrap().clone())
    }
}

#[tokio::test]
async fn indexed_checkpoint_reopen_repeated_resume_and_full_policy_replay() {
    use harness_core::Agent;
    use harness_core::Harness;
    use harness_core::Message;
    use harness_testing::ScriptedProvider;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checkpoint.db");
    let db = Arc::new(open(&path).await);
    let harness = Harness::builder(db.clone()).build();
    let seed = vec![
        Message::user("old"),
        Message::assistant("old answer"),
        Message::user("current"),
        Message::assistant("current answer"),
    ];
    let handle = harness
        .spawn(
            Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(CheckpointContext))
                .instructions("trusted"),
        )
        .seed(seed.into_iter().map(Arc::new).collect())
        .execute()
        .await
        .unwrap();
    handle.join().await.unwrap();
    let id = handle.id();
    let expected = serde_json::to_value(&handle.snapshot().history).unwrap();
    harness.shutdown().await;
    drop(db);
    for _ in 0..2 {
        let db = Arc::new(open(&path).await);
        let full = db.load(id).try_collect::<Vec<_>>().await.unwrap();
        let resume = db.load_resume(id).try_collect::<Vec<_>>().await.unwrap();
        assert!(matches!(*resume[0].event, Event::ContextCheckpoint(_)));
        assert!(full.len() > resume.len());
        assert!(harness_testing::transcript(full).iter().any(|m| m.text() == "old"));
        let history = harness_core::history(resume).unwrap();
        assert_eq!(serde_json::to_value(&history).unwrap(), expected);
        let harness = Harness::builder(db.clone()).build();
        let handle = harness
            .resume(id, Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(Answer)))
            .execute()
            .await
            .unwrap();
        handle.join().await.unwrap();
        assert_eq!(handle.snapshot().turn, 2);
        assert_eq!(serde_json::to_value(&handle.snapshot().history).unwrap(), expected);
        harness.shutdown().await;
    }
    let connection = rusqlite::Connection::open(&path).unwrap();
    let plan: String = connection
        .query_row(
            "EXPLAIN QUERY PLAN SELECT MAX(seq) FROM harness_records
        WHERE agent = ?1 AND json_extract(event, '$.event') = 'context_checkpoint'",
            [id.to_string()],
            |r| r.get(3),
        )
        .unwrap();
    assert!(plan.contains("harness_context_checkpoints"), "{plan}");
}

#[tokio::test]
async fn resume_stream_has_fixed_upper_bound_and_selects_newest_even_if_unsupported() {
    use harness_core::Lineage;
    use harness_core::Message;
    use harness_core::event::ContextCheckpoint;
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("checkpoint.db")).await;
    let agent = AgentId::new();
    db.append(&[event(agent)]).await.unwrap();
    assert_eq!(db.load_resume(agent).try_collect::<Vec<_>>().await.unwrap().len(), 1);
    let checkpoint = |version| {
        Arc::new(Event::from(ContextCheckpoint {
            agent,
            version,
            lineage: Lineage::root(),
            messages: vec![Arc::new(Message::user("current"))],
            turn: 0,
            last_stop: None,
            last_usage: None,
            interrupted: false,
        }))
    };
    db.append(&[checkpoint(1), event(agent)]).await.unwrap();
    let mut stream = db.load_resume(agent);
    assert_eq!(stream.next().await.unwrap().unwrap().seq, 2);
    db.append(&[checkpoint(999), event(agent)]).await.unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap().seq, 3);
    assert!(stream.next().await.is_none());
    let latest = db.load_resume(agent).try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(latest[0].seq, 4);
    let Event::ContextCheckpoint(checkpoint) = &*latest[0].event else { panic!("{:?}", latest[0]) };
    assert_eq!(checkpoint.version, 999);
    assert_eq!(db.load(agent).try_collect::<Vec<_>>().await.unwrap().len(), 5);
}

struct WaitForClose;
#[async_trait]
impl harness_core::Policy for WaitForClose {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "WaitForClose".into()
    }

    async fn run(
        &self,
        session: &mut harness_core::Session,
    ) -> Result<Arc<harness_core::Message>, Error> {
        match session.recv().await {
            Ok(_) | Err(Error::Closed) => {}
            Err(e) => return Err(e),
        }
        Ok(Arc::new(harness_core::Message::assistant("done")))
    }
}

#[tokio::test]
async fn an_agent_runs_in_one_runtime_at_a_time() {
    use harness_core::Agent;
    use harness_core::Harness;
    use harness_testing::ScriptedProvider;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = || Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(WaitForClose));
    let first = Harness::builder(Arc::new(open(&path).await)).build();
    let second = Harness::builder(Arc::new(open(&path).await)).build();

    let running = first.spawn(agent()).execute().await.unwrap();
    let id = running.id();
    let err = second.resume(id, agent()).execute().await.err().unwrap();
    assert!(matches!(err, Error::HeldElsewhere(held) if held == id), "got: {err:?}");

    first.endpoint().close_inbox(id).unwrap();
    running.join().await.unwrap();
    let resumed = second.resume(id, agent()).execute().await.unwrap();
    let err = first.resume(id, agent()).execute().await.err().unwrap();
    assert!(matches!(err, Error::HeldElsewhere(held) if held == id), "got: {err:?}");

    second.endpoint().close_inbox(id).unwrap();
    resumed.join().await.unwrap();
    first.shutdown().await;
    second.shutdown().await;
}

#[tokio::test]
async fn an_agent_whose_finish_could_not_be_appended_is_held_no_longer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let (poll, busy) = (Duration::from_millis(10), Duration::from_millis(50));
    let journal = SqliteJournal::open(&path, poll, busy).await.unwrap();
    let other = open(&path).await;
    let [mine, others, stale, unwritable] = [(); 4].map(|()| AgentId::new());
    for agent in [mine, others, stale, unwritable] {
        journal.append(&[spawned(agent)]).await.unwrap();
    }
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    for agent in [mine, others, stale] {
        journal.append(&[finished(agent)]).await.unwrap_err();
    }
    raw.execute_batch("ROLLBACK").unwrap();
    let not_durable = Arc::new(Event::from(harness_core::event::Custom {
        agent: unwritable,
        kind: "note".into(),
        data: serde_json::json!({}),
        durable: false,
    }));
    journal.append(&[not_durable, finished(unwritable)]).await.unwrap_err();

    // The database names this journal as the agents' owner until it next commits.
    other.append(&[resumed(others)]).await.unwrap_err();
    journal.append(&[spawn_event_after(mine, true, Some(1))]).await.unwrap();
    other.append(&[resumed(others)]).await.unwrap();
    other.append(&[resumed(unwritable)]).await.unwrap();

    // Each agent is held again by the journal that resumed it.
    for (journal, agent) in [(&journal, mine), (&other, mine), (&journal, others)] {
        journal.append(&[resumed(agent)]).await.unwrap_err();
    }
    let result = journal.append(&[spawn_event_after(stale, true, Some(2))]).await;
    assert!(matches!(result, Err(Error::StaleResume(agent)) if agent == stale), "{result:?}");
    journal.append(&[finished(mine)]).await.unwrap();
    other.append(&[finished(others)]).await.unwrap();
}

#[tokio::test]
async fn abandoning_an_agent_another_runtime_runs_fails() {
    use harness_core::Agent;
    use harness_core::Harness;
    use harness_testing::ScriptedProvider;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = || Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(WaitForClose));
    let first = Harness::builder(Arc::new(open(&path).await)).build();
    let reader = open(&path).await;
    let second = Harness::builder(Arc::new(reader.clone())).build();

    let running = first.spawn(agent()).execute().await.unwrap();
    let id = running.id();
    let err = second.abandon(id).await.unwrap_err();
    assert!(matches!(err, Error::HeldElsewhere(held) if held == id), "got: {err:?}");

    first.endpoint().close_inbox(id).unwrap();
    running.join().await.unwrap();
    let records: Vec<Record> = reader.load(id).map(Result::unwrap).collect().await;
    let finished = records.iter().filter(|r| matches!(*r.event, Event::AgentFinished(_))).count();
    assert_eq!(finished, 1, "the agent finishes once, in the runtime that ran it");
    let err = second.abandon(id).await.unwrap_err();
    assert!(matches!(err, Error::AlreadyFinished(_)), "got: {err:?}");
    first.shutdown().await;
    second.shutdown().await;
}

/// A journal whose resume reads return the records captured in `stale`, as a read made before
/// another runtime's latest writes would.
struct StaleReads {
    db: SqliteJournal,
    stale: Vec<Record>,
}

#[async_trait]
impl Journal for StaleReads {
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        self.db.append(events).await
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.db.load(agent)
    }
    fn load_resume(&self, _agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        let copy =
            |r: &Record| Ok(Record { seq: r.seq, ts_millis: r.ts_millis, event: r.event.clone() });
        Box::pin(futures::stream::iter(self.stale.iter().map(copy).collect::<Vec<_>>()))
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>> {
        self.db.agents()
    }
}

#[tokio::test]
async fn abandoning_an_agent_another_runtime_finished_after_the_read_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let id = AgentId::new();
    let crashed = open(&path).await;
    crashed.append(&[spawned(id)]).await.unwrap();
    drop(crashed);
    let db = open(&path).await;
    let stale: Vec<Record> = db.load_resume(id).try_collect().await.unwrap();

    let other = open(&path).await;
    other.append(&[resumed(id)]).await.unwrap();
    other.append(&[finished(id)]).await.unwrap();

    let journal = Arc::new(StaleReads { db: db.clone(), stale });
    let harness = harness_core::Harness::builder(journal).build();
    let err = harness.abandon(id).await.unwrap_err();
    let message = format!("agent {id} has already finished");
    assert!(matches!(&err, Error::Journal(e) if e.contains(&message)), "got: {err:?}");
    let records: Vec<Record> = db.load(id).try_collect().await.unwrap();
    let finishes = records.iter().filter(|r| matches!(*r.event, Event::AgentFinished(_))).count();
    assert_eq!(finishes, 1, "the agent finishes once");
    harness.shutdown().await;
}

/// Holds each spawn until released, after saying it has arrived.
#[derive(Default)]
struct Gate {
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl harness_core::middleware::Middleware<harness_core::middleware::Spawn> for Gate {
    async fn handle(
        &self,
        req: harness_core::middleware::SpawnReq,
        next: harness_core::middleware::Next<harness_core::middleware::Spawn>,
    ) -> Result<harness_core::AgentHandle, Error> {
        self.arrived.notify_one();
        self.release.notified().await;
        next.run(req).await
    }
}

#[tokio::test]
async fn a_resume_that_read_before_another_runtime_finished_the_agent_fails() {
    use harness_core::Agent;
    use harness_core::Harness;
    use harness_testing::ScriptedProvider;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let agent = || Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(WaitForClose));
    let first = Harness::builder(Arc::new(open(&path).await)).build();
    let reader = open(&path).await;
    let second = Harness::builder(Arc::new(reader.clone())).build();
    let running = first.spawn(agent()).prompt("hello").execute().await.unwrap();
    let id = running.id();

    let gate = Arc::new(Gate::default());
    let stale = agent().layer_spawn(gate.clone());
    let resume = tokio::spawn(async move {
        let result = second.resume(id, stale).prompt("again").execute().await;
        (second, result.map(|_| ()))
    });
    gate.arrived.notified().await;
    first.endpoint().close_inbox(id).unwrap();
    running.join().await.unwrap();
    gate.release.notify_one();
    let (second, result) = resume.await.unwrap();
    assert!(matches!(&result, Err(Error::StaleResume(a)) if *a == id), "got: {result:?}");
    let last = reader.last_run(id).await.unwrap().expect("it ran");
    assert!(!last.has_work_left(), "the agent stays finished");

    let resumed = second.resume(id, agent()).execute().await.unwrap();
    second.endpoint().close_inbox(id).unwrap();
    resumed.join().await.unwrap();
    first.shutdown().await;
    second.shutdown().await;
}

#[tokio::test]
async fn dropping_a_journal_releases_its_agents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let (a, b) = (open(&path).await, open(&path).await);
    let id = AgentId::new();
    a.append(&[spawned(id)]).await.unwrap();
    assert!(a.append(&[resumed(id)]).await.is_err(), "the journal holding it refuses it too");
    assert!(b.append(&[resumed(id)]).await.is_err());
    let other = AgentId::new();
    b.append(&[spawned(other)]).await.unwrap();
    drop(a);
    b.append(&[resumed(id)]).await.unwrap();
    assert_eq!(b.load(id).try_collect::<Vec<_>>().await.unwrap().len(), 2);
    assert_eq!(b.agents().try_collect::<Vec<_>>().await.unwrap(), vec![id, other]);

    #[cfg(unix)]
    {
        let owners = || std::fs::read_dir(dir.path().join("journal.db-owners")).unwrap().count();
        assert_eq!(owners(), 1, "one owner file for the journal still holding agents");
        let held = open(&path).await;
        held.append(&[spawned(AgentId::new()), spawned(AgentId::new())]).await.unwrap();
        assert_eq!(owners(), 2, "one owner file per journal, not per agent");
        drop(held);
        assert_eq!(owners(), 1, "a dropped journal's owner file is removed");
        b.append(&[finished(id)]).await.unwrap();
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let linked = open(&link).await;
        assert!(linked.append(&[resumed(other)]).await.is_err(), "a link finds the same lock");
        linked.append(&[resumed(id)]).await.unwrap();
    }
}

#[tokio::test]
async fn an_unfinished_stream_does_not_keep_a_dropped_journals_agents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let (a, b) = (open(&path).await, open(&path).await);
    let id = AgentId::new();
    a.append(&[spawned(id), event(id)]).await.unwrap();
    let mut streams = [a.load(id), a.load_resume(id), a.scan(0)];
    for stream in &mut streams {
        stream.next().await.unwrap().unwrap();
    }
    drop(a);
    b.append(&[resumed(id)]).await.unwrap();
}

#[tokio::test]
async fn of_concurrent_new_agents_at_one_id_exactly_one_is_journaled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let journals = [open(&path).await, open(&path).await];
    let id = AgentId::new();
    let appends: Vec<_> = (0..16)
        .map(|i| {
            let journal = journals[i % 2].clone();
            tokio::spawn(async move { journal.append(&[spawned(id), event(id)]).await })
        })
        .collect();
    let mut won = 0;
    for append in appends {
        match append.await.unwrap() {
            Ok(()) => won += 1,
            Err(Error::AlreadyJournaled(agent)) => assert_eq!(agent, id),
            Err(e) => panic!("got: {e:?}"),
        }
    }
    assert_eq!(won, 1);
    assert_eq!(journals[0].load(id).try_collect::<Vec<_>>().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_new_agent_at_the_id_of_a_finished_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let id = AgentId::new();
    db.append(&[spawned(id)]).await.unwrap();
    db.append(&[finished(id)]).await.unwrap();
    let err = db.append(&[spawned(id), event(id)]).await.unwrap_err();
    assert!(matches!(err, Error::AlreadyJournaled(a) if a == id), "got: {err:?}");
    assert_eq!(db.load(id).try_collect::<Vec<_>>().await.unwrap().len(), 2, "nothing appended");
    db.append(&[resumed(id)]).await.unwrap();
}

#[tokio::test]
async fn append_refuses_events_that_are_not_durable() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let agent = AgentId::new();
    let delta =
        Arc::new(Event::from(harness_core::event::TextDelta { agent, call: 1, text: "hi".into() }));
    let err = db.append(&[event(agent), delta]).await.unwrap_err();
    assert!(matches!(&err, Error::Journal(m) if m.contains("durable")), "got: {err:?}");
    assert!(db.scan(0).try_collect::<Vec<_>>().await.unwrap().is_empty());
}

fn checkpoint(agent: AgentId, text: &str) -> Arc<Event> {
    Arc::new(Event::from(harness_core::event::ContextCheckpoint {
        agent,
        version: 1,
        lineage: harness_core::Lineage::root(),
        messages: vec![Arc::new(harness_core::Message::user(text))],
        turn: 0,
        last_stop: None,
        last_usage: None,
        interrupted: false,
    }))
}

fn idle_agent() -> harness_core::Agent {
    use harness_testing::ScriptedProvider;
    harness_core::Agent::new(Arc::new(ScriptedProvider::new(vec![])), Arc::new(WaitForClose))
}

fn tags(records: &[Record]) -> Vec<String> {
    records.iter().map(|r| r.event.tag().to_string()).collect()
}

#[tokio::test]
async fn removing_a_finished_agent_leaves_nothing_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let (a, b) = (AgentId::new(), AgentId::new());
    db.append(&[spawned(a), spawned(b), event(a), event(b), finished(a)]).await.unwrap();
    let before: Vec<Record> = db.load(b).try_collect().await.unwrap();

    assert_eq!(db.remove_agent(a).await.unwrap(), 3);
    assert!(db.load(a).try_collect::<Vec<_>>().await.unwrap().is_empty());
    assert_eq!(db.agents().try_collect::<Vec<_>>().await.unwrap(), [b]);
    let harness = harness_core::Harness::builder(Arc::new(db.clone())).build();
    let err = harness.resume(a, idle_agent()).execute().await.err().unwrap();
    assert!(matches!(err, Error::NotJournaled(id) if id == a), "got: {err:?}");
    let err = harness.abandon(a).await.unwrap_err();
    assert!(matches!(err, Error::NotJournaled(id) if id == a), "got: {err:?}");
    let after: Vec<Record> = db.load(b).try_collect().await.unwrap();
    assert_eq!(after.iter().map(|r| r.seq).collect::<Vec<_>>(), [2, 4]);
    assert_eq!(serde_json::to_value(&after).unwrap(), serde_json::to_value(&before).unwrap());
    harness.shutdown().await;
}

#[tokio::test]
async fn remove_agent_refuses_running_open_and_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let other = open(&path).await;
    let (mine, theirs) = (AgentId::new(), AgentId::new());
    db.append(&[spawned(mine)]).await.unwrap();
    other.append(&[spawned(theirs)]).await.unwrap();

    let err = db.remove_agent(mine).await.unwrap_err();
    let running = format!("agent {mine} is still running through this journal");
    assert!(matches!(&err, Error::Journal(m) if m.contains(&running)), "got: {err:?}");
    let err = db.remove_agent(theirs).await.unwrap_err();
    assert!(matches!(err, Error::HeldElsewhere(held) if held == theirs), "got: {err:?}");
    drop(other);
    let err = db.remove_agent(theirs).await.unwrap_err();
    let open_message = format!("agent {theirs} is open; abandon it before removing it");
    assert!(matches!(&err, Error::Journal(m) if m.contains(&open_message)), "got: {err:?}");
    let unknown = AgentId::new();
    let err = db.remove_agent(unknown).await.unwrap_err();
    assert!(matches!(err, Error::NotJournaled(id) if id == unknown), "got: {err:?}");
    assert_eq!(db.load(mine).try_collect::<Vec<_>>().await.unwrap().len(), 1);
    assert_eq!(db.load(theirs).try_collect::<Vec<_>>().await.unwrap().len(), 1);

    let harness = harness_core::Harness::builder(Arc::new(db.clone())).build();
    harness.abandon(theirs).await.unwrap();
    assert_eq!(db.remove_agent(theirs).await.unwrap(), 2);
    assert!(db.load(theirs).try_collect::<Vec<_>>().await.unwrap().is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn remove_superseded_keeps_what_resume_and_policies_read() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let agent = AgentId::new();
    let note = Arc::new(Event::Custom(harness_core::event::Custom {
        agent,
        kind: "note".into(),
        data: serde_json::json!("kept"),
        durable: true,
    }));
    let interrupted =
        Arc::new(Event::from(harness_core::event::AgentInterrupted { agent, note: false }));
    db.append(&[spawned(agent), event(agent)]).await.unwrap();
    db.append(&[note, event(agent), interrupted]).await.unwrap();
    db.append(&[checkpoint(agent, "first"), event(agent)]).await.unwrap();
    db.append(&[checkpoint(agent, "second"), event(agent), event(agent)]).await.unwrap();
    let plain = AgentId::new();
    db.append(&[spawned(plain), event(plain)]).await.unwrap();

    struct Read {
        history: serde_json::Value,
        resume: Vec<u64>,
        last: Option<LastRun>,
        notes: Vec<serde_json::Value>,
        spawned: u64,
    }
    let read = || async {
        let all: Vec<Record> = db.load(agent).try_collect().await.unwrap();
        let resume: Vec<Record> = db.load_resume(agent).try_collect().await.unwrap();
        let spawned = all.iter().find(|r| matches!(*r.event, Event::AgentSpawned(_))).unwrap();
        Read {
            spawned: spawned.seq,
            notes: all
                .iter()
                .filter_map(|r| match &*r.event {
                    Event::Custom(custom) => Some(custom.data.clone()),
                    _ => None,
                })
                .collect(),
            last: db.last_run(agent).await.unwrap(),
            history: serde_json::to_value(harness_core::history(all).unwrap()).unwrap(),
            resume: resume.iter().map(|r| r.seq).collect(),
        }
    };
    let before = read().await;
    let removed = db.remove_superseded(agent).await.unwrap();
    assert_eq!(removed, 5, "three messages, an interrupt and a checkpoint");
    let after = read().await;
    assert_eq!(after.history, before.history);
    assert_eq!(after.resume, before.resume);
    assert_eq!((after.last, before.last), (Some(LastRun::Open), Some(LastRun::Open)));
    assert_eq!(after.notes, [serde_json::json!("kept")]);
    assert_eq!(after.spawned, before.spawned);
    let left: Vec<Record> = db.load(agent).try_collect().await.unwrap();
    assert_eq!(
        tags(&left),
        ["agent_spawned", "custom", "context_checkpoint", "message_appended", "message_appended"]
    );
    for from in 0..=left.last().unwrap().seq + 1 {
        let loaded: Vec<Record> = db.load_from(agent, from).try_collect().await.unwrap();
        let expected: Vec<Record> = left.iter().filter(|r| r.seq >= from).map(copy).collect();
        assert_eq!(loaded, expected, "from {from}, also where that record was removed");
        let loaded: Vec<Record> = db.load_back(agent, Some(from)).try_collect().await.unwrap();
        let below = left.iter().rev().filter(|r| r.seq < from);
        assert_eq!(loaded, below.map(copy).collect::<Vec<_>>(), "below {from}");
    }
    assert_eq!(db.remove_superseded(agent).await.unwrap(), 0);
    assert_eq!(db.remove_superseded(plain).await.unwrap(), 0, "no checkpoint");
    assert_eq!(db.load(plain).try_collect::<Vec<_>>().await.unwrap().len(), 2);
}

/// Appends a reply that another program's model made, and then a summary of the history.
struct AppendsAReply;

#[async_trait]
impl harness_core::Policy for AppendsAReply {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AppendsAReply".into()
    }

    async fn run(
        &self,
        session: &mut harness_core::Session,
    ) -> Result<Arc<harness_core::Message>, Error> {
        let reply = Arc::new(harness_core::Message::assistant("made elsewhere"));
        let usage = harness_core::Usage { input_tokens: 1_000, ..Default::default() };
        let stop = harness_core::StopReason::EndTurn;
        session.append_reply(harness_core::Outcome::new(reply.clone(), stop, usage)).await?;
        session.push(harness_core::Message::user("next")).await?;
        let summary = vec![Arc::new(harness_core::Message::user("summary"))];
        session.checkpoint_context(summary).await?;
        Ok(reply)
    }
}

#[tokio::test]
async fn remove_superseded_keeps_the_usage_of_a_reply_made_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let harness = harness_core::Harness::builder(Arc::new(db.clone())).build();
    let provider = Arc::new(harness_testing::ScriptedProvider::new([]));
    let agent = harness_core::Agent::new(provider, Arc::new(AppendsAReply));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
    let used = || async {
        let records: Vec<Record> = db.load(handle.id()).try_collect().await.unwrap();
        harness_core::usage(records)
    };
    assert_eq!(used().await, handle.usage());
    assert!(db.remove_superseded(handle.id()).await.unwrap() > 0);
    assert_eq!(used().await, handle.usage());
}

/// What an agent journals together for a step of its work that used `tokens`.
fn step(agent: AgentId, kind: usize, tokens: u64) -> Vec<Arc<Event>> {
    use harness_core::event::ModelCallCompleted;
    let usage = harness_core::Usage { input_tokens: tokens, ..Default::default() };
    let stop = harness_core::StopReason::EndTurn;
    let reply = |counted| {
        Arc::new(Event::from(harness_core::event::MessageAppended {
            agent,
            message: Arc::new(harness_core::Message::assistant("reply")),
            usage: Some(usage),
            stop: Some(harness_core::StopReason::EndTurn),
            counted,
        }))
    };
    let completed = |turn| {
        Arc::new(Event::from(ModelCallCompleted {
            agent,
            call: 1,
            turn,
            attempt: None,
            model: None,
            stop: stop.clone(),
            usage,
        }))
    };
    match kind {
        0 => vec![reply(false), completed(Some(1))],
        1 => vec![completed(None)],
        2 => vec![reply(true)],
        3 => vec![reply(false)],
        4 => vec![event(agent)],
        5 => vec![Arc::new(Event::from(harness_core::event::ModelAttemptDiscarded {
            agent,
            call: 1,
            turn: Some(1),
            attempt: 1,
            model: "model".into(),
            usage,
            partial: true,
            error: None,
            error_kind: None,
        }))],
        _ => vec![checkpoint(agent, "earlier")],
    }
}

/// Whatever of a call, a sample, a sample appended, a reply made elsewhere, a message, an attempt
/// discarded and a checkpoint come before the newest checkpoint, in any order.
#[tokio::test]
async fn remove_superseded_changes_no_usage() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let used = async |agent| {
        let records: Vec<Record> = db.load(agent).try_collect().await.unwrap();
        harness_core::usage(records)
    };
    for steps in 0..7_usize.pow(3) {
        let steps = [steps % 7, steps / 7 % 7, steps / 49];
        let agent = AgentId::new();
        let mut events = vec![spawned(agent)];
        for (i, kind) in steps.into_iter().enumerate() {
            events.extend(step(agent, kind, 10_u64.pow(i as u32)));
        }
        events.push(checkpoint(agent, "newest"));
        events.extend(step(agent, 0, 1_000));
        db.append(&events).await.unwrap();
        let before = used(agent).await;
        let removed = db.remove_superseded(agent).await.unwrap();
        assert_eq!(used(agent).await, before, "{steps:?}");
        assert_eq!(db.remove_superseded(agent).await.unwrap(), 0, "{steps:?}");
        if !steps.contains(&3) {
            let removable = steps.iter().filter(|kind| ![1, 5].contains(*kind)).count();
            assert_eq!(removed, removable as u64, "{steps:?}");
        }
    }
}

fn copy(r: &Record) -> Record {
    Record { seq: r.seq, ts_millis: r.ts_millis, event: r.event.clone() }
}

#[tokio::test]
async fn head_and_cursors_hold_when_the_newest_records_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = open(&path).await;
    let (kept, removed) = (AgentId::new(), AgentId::new());
    db.append(&[spawned(kept), event(kept)]).await.unwrap();
    db.append(&[spawned(removed), event(removed), finished(removed)]).await.unwrap();
    assert_eq!(db.head().borrow().clone().unwrap(), Some(5));
    assert_eq!(db.advance_cursor("before", 6).await.unwrap(), 6);

    assert_eq!(db.remove_agent(removed).await.unwrap(), 3);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(db.head().borrow().clone().unwrap(), Some(5), "after a poll");
    assert_eq!(db.advance_cursor("after", 6).await.unwrap(), 6);
    drop(db);
    let db = open(&path).await;
    assert_eq!(db.head().borrow().clone().unwrap(), Some(5), "after reopening");
    db.append(&[event(kept)]).await.unwrap();
    let seqs: Vec<u64> = db.scan(0).map_ok(|r| r.seq).try_collect().await.unwrap();
    assert_eq!(seqs, [1, 2, 6]);
}

#[tokio::test]
async fn a_resume_that_read_before_removal_fails() {
    use harness_core::Harness;
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let harness = Harness::builder(Arc::new(db.clone())).build();
    let running = harness.spawn(idle_agent()).prompt("hello").execute().await.unwrap();
    let id = running.id();
    harness.endpoint().close_inbox(id).unwrap();
    running.join().await.unwrap();

    let gate = Arc::new(Gate::default());
    let stale = idle_agent().layer_spawn(gate.clone());
    let resume = async { harness.resume(id, stale).prompt("again").execute().await };
    let remove = async {
        gate.arrived.notified().await;
        let removed = db.remove_agent(id).await.unwrap();
        gate.release.notify_one();
        removed
    };
    let (result, removed) = tokio::join!(resume, remove);
    assert!(removed > 0);
    let result = result.map(|_| ());
    assert!(matches!(&result, Err(Error::StaleResume(a)) if *a == id), "got: {result:?}");
    assert!(db.load(id).try_collect::<Vec<_>>().await.unwrap().is_empty());
    let result = harness.resume(id, idle_agent()).execute().await.map(|_| ());
    assert!(matches!(&result, Err(Error::NotJournaled(a)) if *a == id), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_resume_that_read_before_superseded_records_were_removed_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let id = AgentId::new();
    let run = [spawned(id), event(id), event(id), finished(id)];
    db.append(&run).await.unwrap();
    // The checkpoint alone, then with records after it.
    for later in [vec![], vec![event(id)]] {
        db.append(&[event(id), checkpoint(id, "summary")]).await.unwrap();
        db.append(&later).await.unwrap();
        let read: Vec<Record> = db.load_resume(id).try_collect().await.unwrap();
        assert!(db.remove_superseded(id).await.unwrap() > 0);
        let after = read.last().map(|r| r.seq);
        db.append(&[spawn_event_after(id, true, after)]).await.unwrap();
        db.append(&[finished(id)]).await.unwrap();
    }
}

#[tokio::test]
async fn abandoning_a_removed_agent_after_a_stale_read_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let id = AgentId::new();
    let crashed = open(&path).await;
    crashed.append(&[spawned(id)]).await.unwrap();
    drop(crashed);
    let db = open(&path).await;
    let stale: Vec<Record> = db.load_resume(id).try_collect().await.unwrap();

    let other = open(&path).await;
    other.append(&[resumed(id)]).await.unwrap();
    other.append(&[finished(id)]).await.unwrap();
    assert_eq!(other.remove_agent(id).await.unwrap(), 3);

    let journal = Arc::new(StaleReads { db: db.clone(), stale });
    let harness = harness_core::Harness::builder(journal).build();
    let err = harness.abandon(id).await.unwrap_err();
    let message = format!("agent {id} has no records");
    assert!(matches!(&err, Error::Journal(e) if e.contains(&message)), "got: {err:?}");
    assert!(db.load(id).try_collect::<Vec<_>>().await.unwrap().is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn scan_and_tail_skip_removed_records() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("journal.db")).await;
    let (a, b) = (AgentId::new(), AgentId::new());
    db.append(&[spawned(a), spawned(b), event(a), event(b), finished(a)]).await.unwrap();
    let cursor = db.advance_cursor("consumer", 1).await.unwrap();

    db.remove_agent(a).await.unwrap();
    let seqs: Vec<u64> = db.scan(0).map_ok(|r| r.seq).try_collect().await.unwrap();
    assert_eq!(seqs, [2, 4]);
    let mut tail = db.tail(cursor, CancellationToken::new());
    assert_eq!(next(&mut tail).await.seq, 2);
    assert_eq!(next(&mut tail).await.seq, 4);
    db.append(&[event(b)]).await.unwrap();
    let record = next(&mut tail).await;
    assert_eq!((record.seq, record.event.agent()), (6, Some(b)));
}
