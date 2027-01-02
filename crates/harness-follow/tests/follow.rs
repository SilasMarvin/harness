//! What a [`Follow`] yields, against what the journal holds and what the provider streamed.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Delta;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::Usage;
use harness_follow::Follow;
use harness_follow::Followed;
use harness_middleware::Retry;
use harness_testing::MemoryJournal;
use tokio::time::Instant;

fn overloaded() -> ProviderError {
    ProviderError::new(ProviderErrorKind::Overloaded, "busy")
}

/// What one attempt streams, a character at a time, and how it ends.
#[derive(Clone, Copy)]
enum Attempt {
    Replies(&'static str),
    Fails(&'static str),
    Stalls(&'static str),
}
use Attempt::*;

/// Makes one [`Attempt`] after another.
struct Attempts(Mutex<VecDeque<Attempt>>);

impl Provider for Attempts {
    fn model(&self) -> &str {
        "attempts"
    }

    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let attempt = self.0.lock().unwrap().pop_front().expect("an attempt for each request");
        let (Replies(text) | Fails(text) | Stalls(text)) = attempt;
        let deltas = text.chars().map(|c| ProviderEvent::Delta(Delta::Text(c.into())));
        let deltas = futures::stream::iter(deltas).then(|delta| async {
            tokio::task::yield_now().await;
            delta
        });
        let end = futures::stream::once(async move {
            match attempt {
                Replies(text) => ProviderEvent::Done {
                    content: vec![Block::text(text)],
                    stop: StopReason::EndTurn,
                    usage: Usage::default(),
                },
                Fails(_) => ProviderEvent::Error(overloaded()),
                Stalls(_) => std::future::pending().await,
            }
        });
        deltas.chain(end).boxed()
    }
}

/// What a policy does in its run, and then returns the last reply.
#[derive(Clone, Copy)]
enum Act {
    Call,
    Sample,
    Checkpoint,
}
use Act::*;

struct Acts(Vec<Act>);

#[async_trait]
impl Policy for Acts {
    fn name(&self) -> Cow<'static, str> {
        "acts".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut last = Arc::new(Message::assistant("none"));
        for act in &self.0 {
            session.push(Message::user("go on")).await?;
            let request = session.build_request().await?;
            match act {
                Call => match session.call(request).await {
                    Ok(outcome) => last = outcome.message,
                    Err(Error::Interrupted | Error::Provider(_)) => {}
                    Err(error) => return Err(error),
                },
                Sample => _ = session.sample(request).await,
                Checkpoint => {
                    let shorter = [Message::user("so far"), Message::assistant("not a turn")];
                    session.checkpoint_context(shorter.map(Arc::new).to_vec()).await?;
                }
            }
        }
        Ok(last)
    }
}

fn agent(acts: &[Act], attempts: &[Attempt]) -> Agent {
    let attempts = Attempts(Mutex::new(attempts.iter().copied().collect()));
    let wait = Duration::from_millis(1);
    Agent::new(Arc::new(attempts), Arc::new(Acts(acts.to_vec()))).layer_model(Arc::new(Retry::new(
        NonZeroU32::new(2).unwrap(),
        wait,
        wait,
    )))
}

fn room(events: usize) -> NonZeroUsize {
    NonZeroUsize::new(events).unwrap()
}

async fn records(journal: &dyn Journal, agent: AgentId) -> Vec<Record> {
    journal.load(agent).try_collect().await.unwrap()
}

/// What a UI makes of a stream. It checks that each item makes sense after those before it.
#[derive(Default)]
struct Ui {
    /// What has happened, in short.
    log: Vec<String>,
    records: Vec<Record>,
    /// The turn of each call under way, and the text it has streamed.
    calls: HashMap<u64, (Option<u32>, String)>,
}

impl Ui {
    fn show(&mut self, followed: Followed) {
        match followed {
            Followed::Record(record) => {
                if let Event::MessageAppended(appended) = &*record.event
                    && appended.message.role == Role::Assistant
                {
                    let text = appended.message.text();
                    for (turn, streamed) in self.calls.values() {
                        assert!(turn.is_none() || text.starts_with(streamed), "{streamed}: {text}");
                    }
                    self.log.push(format!("reply {text}"));
                }
                self.records.push(record);
            }
            Followed::CallStarted { call, turn } => {
                assert!(self.calls.is_empty(), "the policy makes one call at a time");
                let last = self.records.iter().rev().find(|record| {
                    matches!(&*record.event, Event::AgentSpawned(_) | Event::AgentFinished(_))
                });
                let over = last.is_some_and(|r| matches!(&*r.event, Event::AgentFinished(_)));
                assert!(!over, "a call starts after the run is over");
                assert!(self.calls.insert(call, (turn, String::new())).is_none());
                self.log.push(format!("start {turn:?}"));
            }
            Followed::Delta { call, delta } => {
                let Delta::Text(piece) = delta else { panic!("{delta:?}") };
                let (turn, text) = self.calls.get_mut(&call).expect("a call under way");
                assert!(turn.is_some());
                text.push_str(&piece);
            }
            Followed::Void { call } => {
                let text = std::mem::take(&mut self.calls.get_mut(&call).unwrap().1);
                assert_ne!(text, "");
                self.log.push(format!("void {text}"));
            }
            Followed::CallEnded { call } => {
                let (turn, text) = self.calls.remove(&call).expect("a call under way");
                self.log.push(format!("end {turn:?} {text}"));
            }
        }
    }

    /// Show all of `follow`.
    async fn of(follow: Follow) -> Self {
        Self::pausing(follow, usize::MAX, None).await
    }

    /// Show all of `follow`, giving way `turns` times after item `at`, or for as long as
    /// anything else has work if `None`.
    async fn pausing(follow: Follow, at: usize, turns: Option<usize>) -> Self {
        let mut ui = Self::default();
        let mut stream = follow.stream().enumerate();
        while let Some((i, followed)) = stream.next().await {
            ui.show(followed.unwrap());
            if i == at {
                match turns {
                    Some(turns) => {
                        for _ in 0..turns {
                            tokio::task::yield_now().await;
                        }
                    }
                    None => tokio::time::sleep(Duration::from_secs(1)).await,
                }
            }
        }
        ui
    }
}

fn until(handle: &Arc<AgentHandle>) -> impl Future<Output = ()> + Send + 'static {
    let handle = handle.clone();
    async move { _ = handle.join().await }
}

const ACTS: [Act; 7] = [Call, Sample, Call, Checkpoint, Call, Sample, Call];
const ATTEMPTS: [Attempt; 9] = [
    Replies("one"),
    Replies("a summary"),
    Fails("tw"),
    Replies("two, which is a longer reply"),
    Stalls("thr"),
    Fails("sum"),
    Fails(""),
    Fails("fo"),
    Replies("four"),
];

/// Runs all of [`ACTS`], and interrupts the attempt that stalls once it has.
async fn run(harness: &Harness) -> Arc<AgentHandle> {
    let mut events = harness.subscribe(room(4096));
    let handle = harness.spawn(agent(&ACTS, &ATTEMPTS)).execute().await.unwrap();
    let handle = Arc::new(handle);
    let interrupted = handle.clone();
    tokio::spawn(async move {
        let mut text = String::new();
        while let Some(event) = events.next().await {
            match &*event {
                Event::ModelAttemptStarted(_) => text.clear(),
                Event::TextDelta(delta) => text.push_str(&delta.text),
                _ => {}
            }
            if text == "thr" {
                interrupted.interrupt(None).unwrap();
                break;
            }
        }
    });
    handle
}

#[tokio::test(start_paused = true)]
async fn a_ui_sees_each_call_start_stream_and_end() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let events = harness.subscribe(room(4096));
    let handle = run(&harness).await;
    let following = tokio::spawn(Ui::of(Follow::new(events, journal.clone(), handle.id())));
    handle.join().await.unwrap();
    harness.shutdown().await;
    let ui = following.await.unwrap();
    assert_eq!(
        ui.log,
        [
            "start Some(1)",
            "reply one",
            "end Some(1) one",
            "start None",
            "end None ",
            "start Some(2)",
            "void tw",
            "reply two, which is a longer reply",
            "end Some(2) two, which is a longer reply",
            "start Some(3)",
            "reply thr",
            "end Some(3) thr",
            "start None",
            "end None ",
            "start Some(4)",
            "void fo",
            "reply four",
            "end Some(4) four",
        ]
    );
    assert_eq!(ui.records, records(&*journal, handle.id()).await);
}

#[tokio::test(start_paused = true)]
async fn a_ui_that_falls_behind_misses_no_record_and_shows_no_text_with_a_hole() {
    let mut logs = BTreeSet::new();
    let pauses = (0..120).flat_map(|at| [Some(10), Some(30), None].map(|turns| (at, turns)));
    for (events, (at, turns)) in
        [1, 4, 12].into_iter().flat_map(|n| pauses.clone().map(move |p| (n, p)))
    {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let events = harness.subscribe(room(events));
        let handle = run(&harness).await;
        let follow = Follow::new(events, journal.clone(), handle.id()).until(until(&handle));
        let ui = Ui::pausing(follow, at, turns).await;
        assert_eq!(ui.records, records(&*journal, handle.id()).await);
        logs.insert(ui.log);
    }
    assert!(logs.len() > 10, "few of them fell behind: {logs:?}");
}

#[tokio::test(start_paused = true)]
async fn a_call_without_a_turn_whose_end_was_lost_has_ended() {
    for (events, at) in (1..24).flat_map(|events| (0..6).map(move |at| (events, at))) {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let events = harness.subscribe(room(events));
        let attempts = [Fails("a"), Fails("b"), Stalls("reply")];
        let handle = harness.spawn(agent(&[Sample, Call], &attempts)).execute().await.unwrap();
        let handle = Arc::new(handle);
        let follow = Follow::new(events, journal, handle.id()).until(until(&handle));
        let cancel = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            handle.cancel();
        };
        // It checks that the sample is over once the call starts.
        tokio::join!(Ui::pausing(follow, at, None), cancel);
    }
}

#[tokio::test(start_paused = true)]
async fn a_ui_goes_on_from_any_record_and_shows_no_call_whose_reply_it_has() {
    let mut from = 0;
    loop {
        // The events of the whole run wait to be received.
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let events = harness.subscribe(room(4096));
        let handle = run(&harness).await;
        handle.join().await.unwrap();
        harness.shutdown().await;
        let all = records(&*journal, handle.id()).await;
        let seq = all.get(from).map_or(all.last().unwrap().seq + 1, |record| record.seq);
        let ui = Ui::of(Follow::new(events, journal, handle.id()).from_seq(seq)).await;
        assert_eq!(ui.records, all[from..]);
        let calls: Vec<_> = ui.log.iter().filter(|line| !line.starts_with("reply")).collect();
        assert!(calls.is_empty(), "from {from}: {calls:?}");
        if from == all.len() {
            break;
        }
        from += 1;
    }
}

#[tokio::test(start_paused = true)]
async fn a_ui_follows_from_one_run_to_the_next() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let events = harness.subscribe(room(4096));
    let first = harness.spawn(agent(&[Call, Sample], &[Replies("one"), Replies("a")]));
    let first = first.execute().await.unwrap();
    first.join().await.unwrap();
    let id = first.id();
    // Its calls have the same numbers as those of the first run.
    let second = harness.resume(id, agent(&[Call], &[Replies("two")])).execute().await.unwrap();
    let following = tokio::spawn(Ui::of(Follow::new(events, journal.clone(), id)));
    second.join().await.unwrap();
    let third = harness.resume(id, agent(&[Call], &[Replies("three")])).execute().await.unwrap();
    third.join().await.unwrap();
    harness.shutdown().await;
    let ui = following.await.unwrap();
    assert_eq!(ui.records, records(&*journal, id).await);
    let end = ["start Some(3)", "reply three", "end Some(3) three"];
    assert!(ui.log.ends_with(&end.map(String::from)), "{:?}", ui.log);
}

/// The last call of the run appends no reply, so only the run's end says that it is over.
#[tokio::test(start_paused = true)]
async fn a_ui_that_falls_behind_a_runs_end_shows_no_call_after_it() {
    for (early, at) in (0..24).flat_map(|at| [(true, at), (false, at)]) {
        let journal = Arc::new(MemoryJournal::new());
        let harness = Harness::builder(journal.clone()).build();
        let attempts = [Replies("one"), Fails("a"), Fails("b")];
        let run = harness.spawn(agent(&[Call, Call], &attempts));
        let (events, handle) = match early {
            true => (harness.subscribe(room(4096)), run.execute().await.unwrap()),
            false => {
                let handle = run.execute().await.unwrap();
                let events = harness.subscribe(room(4096));
                // It has ended before the first read.
                handle.join().await.unwrap();
                (events, handle)
            }
        };
        let follow = Follow::new(events, journal.clone(), handle.id());
        let end = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            harness.shutdown().await;
        };
        let (ui, ()) = tokio::join!(Ui::pausing(follow, at, None), end);
        assert_eq!(ui.records, records(&*journal, handle.id()).await);
    }
}

/// The events of both runs wait to be received while the records are ahead of them.
#[tokio::test(start_paused = true)]
async fn a_call_of_a_run_that_is_over_does_not_start() {
    let first = || agent(&[Call, Call], &[Replies("one"), Fails("a"), Fails("b")]);
    for (second, attempts, calls) in [
        // Its call for turn 2 fails as the first run's did.
        (&[Sample, Call][..], &[Replies("a"), Fails("c"), Fails("d")][..], &[][..]),
        (&[Call], &[Stalls("two")], &["start Some(2)", "end Some(2) two"]),
    ] {
        let mut from = 0;
        loop {
            let journal = Arc::new(MemoryJournal::new());
            let harness = Harness::builder(journal.clone()).build();
            let events = harness.subscribe(room(4096));
            let handle = harness.spawn(first()).execute().await.unwrap();
            handle.join().await.unwrap();
            let resumed = harness.resume(handle.id(), agent(second, attempts));
            let handle = Arc::new(resumed.execute().await.unwrap());
            tokio::time::sleep(Duration::from_secs(1)).await;
            let held = records(&*journal, handle.id()).await;
            let seq = held.get(from).map_or(held.last().unwrap().seq + 1, |record| record.seq);
            let follow = Follow::new(events, journal.clone(), handle.id()).from_seq(seq);
            let cancel = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                handle.cancel();
                _ = handle.join().await;
                harness.shutdown().await;
            };
            let (ui, ()) = tokio::join!(Ui::of(follow), cancel);
            let started = ui.log.iter().filter(|line| !line.starts_with("reply"));
            assert_eq!(started.collect::<Vec<_>>(), calls, "from {from} of {}", held.len());
            assert_eq!(ui.records, records(&*journal, handle.id()).await[from..]);
            if from == held.len() {
                break;
            }
            from += 1;
        }
    }
}

/// Fails every read until an hour has passed.
struct Down {
    memory: Arc<MemoryJournal>,
    since: Instant,
    reads: Mutex<Vec<Duration>>,
}

#[async_trait]
impl Journal for Down {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.memory.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        let at = self.since.elapsed();
        if at > Duration::from_secs(3600) {
            return self.memory.load(agent);
        }
        self.reads.lock().unwrap().push(at);
        futures::stream::once(async { Err(Error::Journal("down".into())) }).boxed()
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.memory.agents()
    }
}

#[tokio::test(start_paused = true)]
async fn reads_are_made_less_often_the_longer_they_fail() {
    let memory = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(memory.clone()).build();
    let events = harness.subscribe(room(4096));
    let handle = run(&harness).await;
    let (since, reads) = (Instant::now(), Mutex::new(vec![]));
    let journal = Arc::new(Down { memory: memory.clone(), since, reads });
    let follow = Follow::new(events, journal.clone(), handle.id()).until(until(&handle));
    let found: Vec<_> =
        follow.stream().filter_map(|followed| async { followed.ok() }).collect().await;
    let count = found.iter().filter(|followed| matches!(followed, Followed::Record(_))).count();
    assert_eq!(count, records(&*memory, handle.id()).await.len());
    let reads = journal.reads.lock().unwrap();
    let waits: Vec<_> = reads.windows(2).map(|at| (at[1] - at[0]).as_millis()).collect();
    assert!(waits.is_sorted() && waits[0] < 1000, "{:?}", &waits[..9]);
    assert!((200..400).contains(&waits.len()), "{} reads in an hour", waits.len());
}

/// Every other read yields a record, if it has one, and then fails.
struct Flaky {
    memory: Arc<MemoryJournal>,
    reads: AtomicUsize,
}

#[async_trait]
impl Journal for Flaky {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        self.memory.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.memory.load(agent)
    }

    fn load_from(&self, agent: AgentId, from: u64) -> BoxStream<'static, Result<Record>> {
        self.read(self.memory.load_from(agent, from))
    }

    fn load_back(&self, agent: AgentId, from: Option<u64>) -> BoxStream<'static, Result<Record>> {
        self.read(self.memory.load_back(agent, from))
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.memory.agents()
    }
}

impl Flaky {
    fn read(
        &self,
        records: BoxStream<'static, Result<Record>>,
    ) -> BoxStream<'static, Result<Record>> {
        if self.reads.fetch_add(1, SeqCst) % 2 == 1 {
            return records;
        }
        let failed = async { Err(Error::Journal("the read failed".into())) };
        records.take(1).chain(futures::stream::once(failed)).boxed()
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_that_fails_is_reported_and_made_again() {
    let memory = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(memory.clone()).build();
    let events = harness.subscribe(room(4096));
    let handle = run(&harness).await;
    let journal = Arc::new(Flaky { memory: memory.clone(), reads: AtomicUsize::new(0) });
    let follow = Follow::new(events, journal, handle.id()).until(until(&handle));
    let (mut ui, mut failures) = (Ui::default(), 0);
    let mut stream = follow.stream();
    while let Some(followed) = stream.next().await {
        match followed {
            Ok(followed) => ui.show(followed),
            Err(Error::Journal(_)) => failures += 1,
            Err(error) => panic!("{error}"),
        }
    }
    assert!(failures > 2);
    assert_eq!(ui.records, records(&*memory, handle.id()).await);
}

#[tokio::test(start_paused = true)]
async fn an_agent_whose_journal_fails_is_followed_to_its_last_record() {
    for appends in 1..20 {
        let journal = Arc::new(MemoryJournal::new());
        journal.fail_after(appends);
        let harness = Harness::builder(journal.clone()).build();
        let events = harness.subscribe(room(4096));
        let handle = run(&harness).await;
        let follow = Follow::new(events, journal.clone(), handle.id()).until(until(&handle));
        let ui = Ui::of(follow).await;
        assert!(handle.join().await.is_err() || appends > 15, "{appends}");
        assert_eq!(ui.records, records(&*journal, handle.id()).await);
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_runs_elsewhere_is_polled() {
    let journal = Arc::new(MemoryJournal::new());
    let runs = Harness::builder(journal.clone()).build();
    let here = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let handle = run(&runs).await;
    let events = here.subscribe(room(1));
    here.shutdown().await;
    let follow = Follow::new(events, journal.clone(), handle.id())
        .poll_every(Duration::from_secs(5))
        .until(tokio::time::sleep(Duration::from_secs(12)));
    let mut stream = follow.stream();
    let first = stream.next().await.unwrap().unwrap();
    handle.join().await.unwrap();
    let all = records(&*journal, handle.id()).await;
    let begun = Instant::now();
    let mut ui = Ui::default();
    ui.show(first);
    while ui.records.len() < all.len() {
        ui.show(stream.next().await.unwrap().unwrap());
    }
    assert!(begun.elapsed() <= Duration::from_secs(5), "{:?}", begun.elapsed());
    assert_eq!(ui.records, all);
    assert!(stream.next().await.is_none());
}
