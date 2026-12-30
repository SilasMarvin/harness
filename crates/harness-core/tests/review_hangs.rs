//! Review findings: futures that never return, and locks held while foreign code runs. Each test
//! fails on 74b2c2f.

mod common;

use std::pin::pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use async_trait::async_trait;
use common::looping;
use common::policy;
use common::provider;
use common::waiting;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Record;
use harness_core::event::CustomEvent;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

const SOON: Duration = Duration::from_secs(5);

fn cap(n: usize) -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(n).unwrap()
}

/// What `run` returns, or a failure if it takes too long, as when its thread is deadlocked.
fn on_a_thread<T: Send + 'static>(what: &str, run: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(run()));
    match rx.recv_timeout(SOON * 3) {
        Ok(output) => output,
        Err(error) => panic!("{what}: {error}"),
    }
}

/// `SpawnReq` and `start` hold a `TaskTracker` token inside the caller's future, so a shutdown
/// waits for a future that the same task holds and no longer polls.
#[tokio::test]
async fn shutdown_returns_while_the_caller_holds_a_spawn_it_does_not_poll() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider([]), waiting());
    let mut spawn = pin!(harness.spawn(agent).execute());
    // What `select! { spawned = &mut spawn => .., () = stop => harness.shutdown().await }` does.
    assert!(futures::poll!(spawn.as_mut()).is_pending());
    let shutdown = tokio::time::timeout(SOON, harness.shutdown()).await;
    assert!(shutdown.is_ok(), "shutdown waits for a spawn that waits for its caller");
}

/// A journal whose loads never yield.
struct NeverLoads(MemoryJournal);

#[async_trait]
impl Journal for NeverLoads {
    async fn append(&self, events: &[Arc<Event>]) -> harness_core::Result<()> {
        self.0.append(events).await
    }
    fn load(&self, _: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        futures::stream::pending().boxed()
    }
    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        self.0.agents()
    }
}

/// The same for an abandon that is reading the journal.
#[tokio::test]
async fn shutdown_returns_while_the_caller_holds_an_abandon_it_does_not_poll() {
    let harness = Harness::builder(Arc::new(NeverLoads(MemoryJournal::new()))).build();
    let mut abandon = pin!(harness.abandon(AgentId::new()));
    assert!(futures::poll!(abandon.as_mut()).is_pending());
    let shutdown = tokio::time::timeout(SOON, harness.shutdown()).await;
    assert!(shutdown.is_ok(), "shutdown waits for an abandon that waits for its caller");
}

/// Dropping a `Harness` where the executor cannot spawn, with an agent running, skips `stopped()`
/// for good: nothing closes endpoints and subscriptions once the agents have finished.
#[test]
fn a_harness_dropped_outside_its_runtime_closes_endpoints_and_subscriptions() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (harness, endpoint, handle, mut events) = rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let endpoint = harness.endpoint();
        let events = harness.subscribe(cap(64));
        let agent = Agent::new(provider([]), waiting());
        let handle = harness.spawn(agent).execute().await.unwrap();
        (harness, endpoint, handle, events)
    });
    drop(harness);
    rt.block_on(async {
        let joined = tokio::time::timeout(SOON, handle.join()).await.expect("the agent stops");
        assert!(matches!(joined, Err(Error::ShutDown)), "{joined:?}");
        let received = tokio::time::timeout(Duration::from_secs(2), endpoint.recv()).await;
        let ended = async { while events.recv().await.is_ok() {} };
        let ended = tokio::time::timeout(Duration::from_secs(2), ended).await;
        assert!(
            received.is_ok() && ended.is_ok(),
            "endpoint closed: {}, subscription ended: {}",
            received.is_ok(),
            ended.is_ok()
        );
    });
}

/// Panics when woken, as an executor does whose `wake` sends to a queue that is full.
struct Panics;

impl Wake for Panics {
    fn wake(self: Arc<Self>) {
        panic!("this waker panics");
    }
}

/// `After::run` runs foreign wakers in a plain loop, so one that panics loses every wake after it.
#[tokio::test]
async fn a_subscribers_panicking_waker_does_not_strand_a_spawn() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(cap(64));
    let waker = Waker::from(Arc::new(Panics));
    assert!(events.next().poll_unpin(&mut Context::from_waker(&waker)).is_pending());
    let agent = Agent::new(provider([]), waiting());
    // On a task of its own, since a timeout polls what it guards once more when it expires.
    let harness = Arc::new(harness);
    let spawner = harness.clone();
    let spawn = tokio::spawn(async move { spawner.spawn(agent).execute().await.map(drop) });
    let spawned = tokio::time::timeout(SOON, spawn).await;
    assert!(spawned.is_ok(), "the spawn never returns");
}

/// The same in `Driver::end`: it has marked the agent ended when the wake panics, so nothing ever
/// frees the id or fails the requests that wait on it.
#[tokio::test]
async fn a_subscribers_panicking_waker_does_not_strand_a_request() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let asker = harness.endpoint();
    let inbox = harness.reserve_inbox();
    let id = inbox.id();
    let request =
        tokio::spawn(
            async move { asker.request(id, text_content("q"), Duration::MAX).await.map(drop) },
        );
    tokio::task::yield_now().await;
    let mut events = harness.subscribe(cap(64));
    let waker = Waker::from(Arc::new(Panics));
    assert!(events.next().poll_unpin(&mut Context::from_waker(&waker)).is_pending());
    // Reports the queued request as dropped, which wakes the subscriber.
    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(inbox)));
    let answered = tokio::time::timeout(SOON, request).await;
    assert!(answered.is_ok(), "the request never returns; the drop panicked: {}", dropped.is_err());
}

/// `Driver::launch` locks the parent, then the agent the reservation is for, before it looks
/// whether that one has started. Here they are one agent, which locks itself out. With a running
/// ancestor's reservation the two locks are taken against the order of a cancel.
#[test]
fn spawning_into_the_spawners_own_reservation_fails() {
    on_a_thread("the spawn", || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let spawned = rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let inbox = Arc::new(harness.reserve_inbox());
            let own = inbox.clone();
            let spawns = policy(move |session| {
                let own = own.clone();
                async move {
                    let child = Agent::new(provider([]), waiting());
                    let spawn = session.cx().spawn(child, Lifetime::Agent).inbox(&own);
                    match spawn.execute().await {
                        Err(Error::InvalidSpawn(_)) => Ok(Arc::new(Message::assistant("refused"))),
                        other => panic!("{:?}", other.map(drop)),
                    }
                }
                .boxed()
            });
            let agent = Agent::new(provider([]), spawns);
            let handle = harness.spawn(agent).inbox(&inbox).execute().await.unwrap();
            handle.join().await
        });
        assert_eq!(spawned.unwrap().text(), "refused");
    });
}

/// Cancels `rounds` agents, each while its sub-agent spawns into a reservation that an agent has
/// already taken: the parent's own, or that of an agent outside the tree.
fn spawns_into_a_taken_reservation(rounds: usize, parents_own: bool) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        for _ in 0..rounds {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let own = Arc::new(harness.reserve_inbox());
            let others = Arc::new(harness.reserve_inbox());
            let other = Agent::new(provider([]), waiting());
            harness.spawn(other).inbox(&others).execute().await.unwrap();
            let taken = if parents_own { own.clone() } else { others.clone() };
            let running = Arc::new(tokio::sync::Notify::new());
            let started = running.clone();
            let parent = policy(move |session| {
                let (taken, started) = (taken.clone(), started.clone());
                let spawns = policy(move |session| {
                    let taken = taken.clone();
                    async move {
                        for _ in 0..200 {
                            let agent = Agent::new(provider([]), waiting());
                            let spawn = session.cx().spawn(agent, Lifetime::Agent).inbox(&taken);
                            assert!(spawn.execute().await.is_err());
                        }
                        Ok(Arc::new(Message::assistant("done")))
                    }
                    .boxed()
                });
                async move {
                    let child = Agent::new(provider([]), spawns);
                    session.cx().spawn(child, Lifetime::Agent).execute().await?;
                    started.notify_one();
                    session.cx().cancel_token().cancelled().await;
                    Err(Error::Cancelled)
                }
                .boxed()
            });
            let parent = Agent::new(provider([]), parent);
            let handle = harness.spawn(parent).inbox(&own).execute().await.unwrap();
            running.notified().await;
            handle.cancel();
            assert!(handle.join().await.is_err());
            harness.shutdown().await;
        }
    });
}

/// The same with two agents: the sub-agent's spawn locks itself and then its parent, and the
/// parent's cancel locks the parent and then the sub-agent.
#[test]
fn spawning_into_an_ancestors_reservation_does_not_deadlock_with_its_cancel() {
    // The same program ends if no lock is taken against the order of the tree.
    on_a_thread("into another agent's", || spawns_into_a_taken_reservation(100, false));
    on_a_thread("into the parent's", || spawns_into_a_taken_reservation(100, true));
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "review.mark";
}

/// The last reference to a task, whose future emits an event when it is dropped, as that of
/// `Cx::invoke_tool` does.
struct EmitsOnDrop(OnceLock<Cx>);

#[allow(clippy::manual_noop_waker, reason = "it has a drop of its own")]
impl Wake for EmitsOnDrop {
    fn wake(self: Arc<Self>) {}
}

impl Drop for EmitsOnDrop {
    fn drop(&mut self) {
        self.0.get().unwrap().emit(&Mark).unwrap();
    }
}

/// `Events::poll_next` replaces, and so drops, the previous waker under the queue's lock.
#[test]
fn a_subscription_drops_a_replaced_waker_without_its_lock() {
    on_a_thread("polling the subscription", || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let mut events = harness.subscribe(cap(64));
        let first = Arc::new(EmitsOnDrop(OnceLock::new()));
        first.0.set(cx).unwrap_or_else(|_| unreachable!());
        let waker = Waker::from(first);
        let _ = events.next().poll_unpin(&mut Context::from_waker(&waker));
        drop(waker);
        let polled = events.next().poll_unpin(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(polled, Poll::Pending | Poll::Ready(Some(_))));
    });
}

/// Panics when it is dropped, once.
struct PanicsOnDrop(MemoryJournal, AtomicBool);

#[async_trait]
impl Journal for PanicsOnDrop {
    async fn append(&self, events: &[Arc<Event>]) -> harness_core::Result<()> {
        self.0.append(events).await
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        self.0.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        self.0.agents()
    }
}

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        if !self.1.swap(true, SeqCst) && !std::thread::panicking() {
            panic!("this journal panics when dropped");
        }
    }
}

/// `RuntimeShared::stopped` releases the journal before it closes the bus.
#[tokio::test]
async fn a_journal_that_panics_when_dropped_does_not_strand_subscribers() {
    let journal = PanicsOnDrop(MemoryJournal::new(), AtomicBool::new(false));
    let harness = Harness::builder(Arc::new(journal)).build();
    let mut events = harness.subscribe(cap(64));
    // Keeps the runtime alive, as any handle or `Cx` that outlives the harness does.
    let handle = harness.spawn(looping([Step::text("done")])).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    drop(harness);
    let ended = async { while events.recv().await.is_ok() {} };
    let ended = tokio::time::timeout(Duration::from_secs(2), ended).await;
    assert!(ended.is_ok(), "the subscription never ends");
    drop(handle);
}

/// A resume that is dropped before its write leaves its id registered until the pump has run, so
/// the retry after a timeout fails with `DuplicateAgent` though nothing runs or is reserved.
#[tokio::test]
async fn a_resume_dropped_before_its_write_can_be_made_again() {
    let journal = Arc::new(MemoryJournal::new());
    journal.fail_after(2);
    let harness = Harness::builder(journal.clone()).build();
    let crashed = looping([common::calls("held", &["a"])]).tool(Arc::new(Held));
    let handle = harness.spawn(crashed).prompt("go").execute().await.unwrap();
    assert!(handle.join().await.is_err());
    journal.fail_after(usize::MAX);
    let agent = || looping([Step::text("done")]).tool(Arc::new(Held));
    let resumed = common::drop_after(8, harness.resume(handle.id(), agent()).execute()).await;
    assert!(resumed.is_none(), "its tool is still recovering");
    let again = harness.resume(handle.id(), agent()).execute();
    let again = tokio::time::timeout(Duration::from_millis(500), again).await;
    let refused = matches!(again, Ok(Err(Error::DuplicateAgent(_))));
    assert!(!refused, "the dropped resume still holds the id");
}

/// A tool whose recovery takes forever.
struct Held;

#[async_trait]
impl harness_core::DynTool for Held {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "held".into(),
            description: "Held.".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn invoke(
        &self,
        _: serde_json::Value,
        _: Cx,
    ) -> Result<harness_core::ToolValue, harness_core::ToolError> {
        Ok(harness_core::ToolValue::text("ok"))
    }
    async fn recover(
        &self,
        _: harness_core::UnansweredCall,
    ) -> Option<Result<harness_core::ToolValue, harness_core::ToolError>> {
        std::future::pending().await
    }
}

/// An error whose payload, a caller's own type, reaches the agent when dropped.
struct TouchesAgent(Cx);

impl std::fmt::Debug for TouchesAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TouchesAgent")
    }
}

impl std::fmt::Display for TouchesAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("touches the agent")
    }
}

impl std::error::Error for TouchesAgent {}

impl Drop for TouchesAgent {
    fn drop(&mut self) {
        let _ = self.0.turn();
    }
}

struct FailsOnceStopped;

#[async_trait]
impl harness_core::middleware::Middleware<harness_core::middleware::ModelCall>
    for FailsOnceStopped
{
    async fn handle(
        &self,
        req: harness_core::middleware::ModelCallReq,
        _: harness_core::middleware::Next<harness_core::middleware::ModelCall>,
    ) -> harness_core::Result<harness_core::Outcome> {
        // The cancel comes while the chain fails, in the poll that ends it.
        req.cx.cancel(req.cx.agent_id())?;
        Err(std::io::Error::other(TouchesAgent(req.cx.clone())).into())
    }
}

/// `Inner::reply` drops the error a chain ended with, here because a stop is what counts, under the
/// agent's lock. `Error::Io` holds a caller's own type.
#[test]
fn a_chains_error_is_dropped_without_the_agents_lock() {
    on_a_thread("the cancelled call", || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let agent = looping([]).layer_model(Arc::new(FailsOnceStopped));
            let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
            assert!(matches!(handle.join().await, Err(Error::Cancelled)));
        });
    });
}
