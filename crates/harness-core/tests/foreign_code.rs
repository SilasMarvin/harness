//! Code that is not core's: wakers, futures, and what is dropped of a user's. It runs with no lock
//! held, so it may call back into the agent it belongs to, and a panic in it ends nothing else.

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use async_trait::async_trait;
use common::Gate;
use common::ONE;
use common::SOON;
use common::calls;
use common::cap;
use common::in_own_process;
use common::looping;
use common::on_a_thread;
use common::policy;
use common::provider;
use common::run_inline;
use common::tool;
use common::waiting;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Record;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::middleware::Operation;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde_json::json;

/// Panics when woken, as an executor does whose `wake` sends to a queue that is full.
struct Panics;

impl Wake for Panics {
    fn wake(self: Arc<Self>) {
        panic!("this waker panics");
    }
}

/// Poll `future` once with a waker that panics when it is woken.
fn poll_panicking(future: &mut (impl Future + Unpin)) {
    let waker = Waker::from(Arc::new(Panics));
    assert!(future.poll_unpin(&mut Context::from_waker(&waker)).is_pending());
}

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

#[tokio::test]
async fn an_askers_panicking_waker_does_not_fail_the_answer() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let mut request = asker.request(answerer.id(), text_content("q"), Duration::MAX).boxed();
    poll_panicking(&mut request);
    answerer.reply(&answerer.recv().await.unwrap(), text_content("a")).unwrap();
    assert_eq!(request.await.unwrap().text(), "a");
}

#[tokio::test]
async fn a_shutdown_ends_everything_whatever_wakers_panic() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut handles = Vec::new();
    for _ in 0..8 {
        handles.push(harness.spawn(Agent::new(provider([]), waiting())).execute().await.unwrap());
    }
    let inbox = harness.reserve_inbox();
    let mut endpoint = harness.endpoint();
    endpoint.send(inbox.id(), text_content("dropped by the shutdown")).unwrap();
    let mut events = harness.subscribe(cap(64));
    poll_panicking(&mut events.next());
    let mut joins: Vec<_> = handles.iter().map(|handle| handle.join().boxed()).collect();
    joins.iter_mut().for_each(poll_panicking);
    poll_panicking(&mut endpoint.recv().boxed());
    let mut first = harness.shutdown().boxed();
    // Its waker is the last to be woken.
    poll_panicking(&mut first);
    assert!(tokio::time::timeout(SOON, harness.shutdown()).await.is_ok(), "the shutdown hangs");
    for join in joins {
        let joined = tokio::time::timeout(SOON, join).await;
        assert!(matches!(joined, Ok(Err(Error::ShutDown))), "{joined:?}");
    }
    assert!(matches!(endpoint_closed(&mut endpoint).await, Error::Closed));
    while events.recv().await.is_ok() {}
}

async fn endpoint_closed(endpoint: &mut Endpoint) -> Error {
    tokio::time::timeout(SOON, endpoint.recv()).await.expect("the endpoint closes").unwrap_err()
}

/// Polls the token of its call with a waker that panics, then waits.
fn panics_when_stopped() -> Arc<dyn DynTool> {
    tool("panics", |_, cx: Cx| {
        async move {
            let mut cancelled = Box::pin(cx.cancel_token().cancelled_owned());
            poll_panicking(&mut cancelled);
            // Made after it, so the panic comes before their turn.
            let _others = [cx.cancel_token(), cx.cancel_token()];
            std::future::pending().await
        }
        .boxed()
    })
}

/// A cancel token that a call was given is where a user's waker can break core's own waits, or
/// those of the agent's other calls.
#[tokio::test]
async fn a_cancel_tokens_panicking_waker_strands_nobody() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let heard = Arc::new(AtomicUsize::new(0));
    let hears = heard.clone();
    let waits = tool("waits", move |_, cx: Cx| {
        let hears = hears.clone();
        async move {
            let _heard = CountsDrop(hears);
            cx.cancel_token().cancelled().await;
            Ok(ToolValue::text("heard"))
        }
        .boxed()
    });
    let step = Step::tool_uses(vec![
        ("a", "panics", json!({})),
        ("b", "waits", json!({})),
        ("c", "waits", json!({})),
    ]);
    let agent = looping([step]).tool(panics_when_stopped()).tool(waits);
    let mut events = harness.subscribe(cap(64));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let mut started = 0;
    while started < 3 {
        let event = events.recv().await.unwrap();
        started += usize::from(matches!(&*event, Event::ToolCallStarted(_)));
    }
    tokio::task::yield_now().await;
    handle.cancel();
    let joined = tokio::time::timeout(SOON, handle.join()).await;
    assert!(matches!(joined, Ok(Err(Error::Cancelled))), "{joined:?}");
    assert_eq!(heard.load(SeqCst), 2);
    assert!(tokio::time::timeout(SOON, harness.shutdown()).await.is_ok(), "the shutdown hangs");
}

/// The same with the token of the agent itself, which outlives the panic in the agent's `Cx`.
#[tokio::test]
async fn an_agents_cx_is_whole_after_a_cancel_tokens_waker_panics() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let waits = policy(|session| {
        async move {
            let cx = session.cx().clone();
            let mut cancelled = Box::pin(cx.cancel_token().cancelled_owned());
            poll_panicking(&mut cancelled);
            assert!(session.recv().await.is_err());
            assert!(cx.cancel_token().is_cancelled());
            assert!(session.cx().cancel_token().is_cancelled());
            Err(Error::Cancelled)
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), waits)).execute().await.unwrap();
    while !harness.live_agents().iter().all(|agent| agent.waiting_for_input) {
        tokio::task::yield_now().await;
    }
    handle.cancel();
    let joined = tokio::time::timeout(SOON, handle.join()).await;
    assert!(matches!(joined, Ok(Err(Error::Cancelled))), "{joined:?}");
}

struct CountsDrop(Arc<AtomicUsize>);

impl Drop for CountsDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, SeqCst);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "test.mark";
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

/// Subscribing with a new waker drops the one before, whose drop emits an event here.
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

/// A waker that panics when the last of it is dropped.
struct WakerPanicsOnDrop(PanicsOnDrop);

#[allow(clippy::manual_noop_waker, reason = "it has a drop of its own")]
impl Wake for WakerPanicsOnDrop {
    fn wake(self: Arc<Self>) {
        std::mem::forget(self);
    }
}

fn waker_that_panics_on_drop() -> Waker {
    Waker::from(Arc::new(WakerPanicsOnDrop(PanicsOnDrop)))
}

#[tokio::test]
async fn a_replaced_waker_that_panics_when_dropped_fails_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let receives = policy(|session| {
        async move {
            let mut recv = session.recv().boxed();
            let waker = waker_that_panics_on_drop();
            assert!(recv.poll_unpin(&mut Context::from_waker(&waker)).is_pending());
            drop(waker);
            assert!(recv.poll_unpin(&mut Context::from_waker(Waker::noop())).is_pending());
            drop(recv);
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), receives)).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
}

/// Once woken, polls its subscription dry with a waker that panics when dropped, and drops it.
struct Unsubscribes(Mutex<Option<Events>>);

impl Wake for Unsubscribes {
    fn wake(self: Arc<Self>) {
        let Some(mut events) = self.0.lock().unwrap().take() else { return };
        let waker = waker_that_panics_on_drop();
        while events.next().poll_unpin(&mut Context::from_waker(&waker)).is_ready() {}
    }
}

/// It is gone by the time its own turn to be woken comes.
#[tokio::test]
async fn a_subscription_dropped_as_another_is_woken_fails_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut first = harness.subscribe(cap(64));
    let waker = Waker::from(Arc::new(Unsubscribes(Mutex::new(Some(harness.subscribe(cap(64)))))));
    assert!(first.next().poll_unpin(&mut Context::from_waker(&waker)).is_pending());
    let handle = harness.spawn(looping([Step::text("done")])).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
}

/// Panics when it is dropped, once.
struct JournalPanicsOnDrop(MemoryJournal, AtomicBool);

#[async_trait]
impl Journal for JournalPanicsOnDrop {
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

impl Drop for JournalPanicsOnDrop {
    fn drop(&mut self) {
        if !self.1.swap(true, SeqCst) && !std::thread::panicking() {
            panic!("this journal panics when dropped");
        }
    }
}

#[tokio::test]
async fn a_journal_that_panics_when_dropped_does_not_strand_subscribers() {
    let journal = JournalPanicsOnDrop(MemoryJournal::new(), AtomicBool::new(false));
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

/// A future that panics when it is dropped, and has returned by then.
struct ReturnsThenPanics<'a, T>(BoxFuture<'a, T>, PanicsOnDrop);

impl<T> Future for ReturnsThenPanics<'_, T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let _ = &self.1;
        self.0.poll_unpin(cx)
    }
}

/// A journal whose appends store their events and panic when they are dropped.
struct AppendsPanic(MemoryJournal);

impl Journal for AppendsPanic {
    fn append<'a: 'b, 'e: 'b, 'b>(
        &'a self,
        events: &'e [Arc<Event>],
    ) -> BoxFuture<'b, harness_core::Result<()>>
    where
        Self: 'b,
    {
        Box::pin(ReturnsThenPanics(self.0.append(events), PanicsOnDrop))
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        self.0.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        self.0.agents()
    }
}

#[tokio::test]
async fn an_append_that_panics_when_dropped_counts_as_what_it_returned() {
    let harness = Harness::builder(Arc::new(AppendsPanic(MemoryJournal::new()))).build();
    let handle = harness.spawn(looping([Step::text("done")])).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    assert!(tokio::time::timeout(SOON, harness.shutdown()).await.is_ok(), "the shutdown hangs");
}

/// An error of a user's own type, which reaches the agent when it is shown and when it is dropped.
struct TouchesAgent(Cx);

impl std::fmt::Debug for TouchesAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TouchesAgent")
    }
}

impl std::fmt::Display for TouchesAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "failed in turn {}", self.0.turn())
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
impl Middleware<ModelCall> for FailsOnceStopped {
    async fn handle(&self, req: ModelCallReq, _: Next<ModelCall>) -> harness_core::Result<Outcome> {
        // The cancel comes while the chain fails, in the poll that ends it.
        req.cx.cancel(req.cx.agent_id())?;
        Err(std::io::Error::other(TouchesAgent(req.cx.clone())).into())
    }
}

/// The agent was stopped, so the error its chain ended with is dropped unseen.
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

/// Fails with an error that panics when dropped, in the poll in which its agent is cancelled.
struct FailsBadlyOnceStopped;

#[async_trait]
impl Middleware<ModelCall> for FailsBadlyOnceStopped {
    async fn handle(&self, req: ModelCallReq, _: Next<ModelCall>) -> harness_core::Result<Outcome> {
        req.cx.cancel(req.cx.agent_id())?;
        Err(std::io::Error::other(ErrorPanicsOnDrop(PanicsOnDrop)).into())
    }
}

#[derive(Debug)]
struct ErrorPanicsOnDrop(#[allow(dead_code, reason = "for its drop")] PanicsOnDrop);

impl std::fmt::Display for ErrorPanicsOnDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("failed")
    }
}

impl std::error::Error for ErrorPanicsOnDrop {}

#[tokio::test]
async fn an_unseen_error_that_panics_when_dropped_fails_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = looping([]).layer_model(Arc::new(FailsBadlyOnceStopped));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::Cancelled)));
}

/// An error whose message panics.
#[derive(Debug)]
struct Unprintable;

impl std::fmt::Display for Unprintable {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        panic!("this error has no message")
    }
}

impl std::error::Error for Unprintable {}

#[tokio::test]
async fn an_error_whose_message_panics_finishes_its_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let fails = policy(|_| async { Err(Error::from(std::io::Error::other(Unprintable))) }.boxed());
    let handle = harness.spawn(Agent::new(provider([]), fails)).execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::Io(_))));
    let events = journal.events_of(handle.id());
    let Event::AgentFinished(finished) = &**events.last().unwrap() else { panic!("{events:?}") };
    assert!(finished.error.as_ref().unwrap().contains("this error has no message"));
}

/// A journal whose appends fail with an error that panics when it is dropped.
struct AppendsFailBadly;

#[async_trait]
impl Journal for AppendsFailBadly {
    async fn append(&self, _: &[Arc<Event>]) -> harness_core::Result<()> {
        Err(std::io::Error::other(ErrorPanicsOnDrop(PanicsOnDrop)).into())
    }
    fn load(&self, _: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        futures::stream::empty().boxed()
    }
    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        futures::stream::empty().boxed()
    }
}

#[tokio::test]
async fn a_journal_error_that_panics_when_dropped_fails_the_write_alone() {
    let harness = Harness::builder(Arc::new(AppendsFailBadly)).build();
    let spawned = harness.spawn(looping([])).execute().await;
    assert!(matches!(spawned, Err(Error::Journal(error)) if error.contains("failed")));
}

struct FailsAlways;

#[async_trait]
impl Middleware<ModelCall> for FailsAlways {
    async fn handle(&self, req: ModelCallReq, _: Next<ModelCall>) -> harness_core::Result<Outcome> {
        Err(std::io::Error::other(TouchesAgent(req.cx.clone())).into())
    }
}

/// It is in the call's `ModelCallFailed` and, as the policy returns it, in the `AgentFinished`.
#[test]
fn a_users_error_is_shown_without_the_agents_lock() {
    on_a_thread("the failed call", || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let mut events = harness.subscribe(cap(64));
            let agent = looping([]).layer_model(Arc::new(FailsAlways));
            let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
            assert!(matches!(handle.join().await, Err(Error::Io(_))));
            let mut shown = Vec::new();
            while let Some(event) = events.try_recv().unwrap() {
                match &*event {
                    Event::ModelCallFailed(failed) => shown.push(failed.error.clone()),
                    Event::AgentFinished(finished) => shown.extend(finished.error.clone()),
                    _ => {}
                }
            }
            assert_eq!(shown, ["io error: failed in turn 0", "io error: failed in turn 0"]);
        });
    });
}

/// Stops only a while after it is cancelled.
fn lingering() -> Agent {
    let policy = policy(|session| {
        async move {
            session.cx().cancel_token().cancelled().await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            Err(Error::Cancelled)
        }
        .boxed()
    });
    Agent::new(provider([]), policy)
}

#[derive(Debug)]
struct PanicsOnDrop;

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            panic!("this guard panics when dropped");
        }
    }
}

#[tokio::test]
async fn an_interrupted_call_whose_future_panics_when_dropped_waits_for_its_sub_agents() {
    let harness = Arc::new(Harness::builder(Arc::new(NoopJournal)).build());
    let child: Arc<Mutex<Option<AgentId>>> = Arc::default();
    let spawned = child.clone();
    let spawns = tool("spawns", move |_, cx: Cx| {
        let spawned = spawned.clone();
        async move {
            let _guard = PanicsOnDrop;
            let child = cx.spawn(lingering(), Lifetime::Call).execute().await?;
            *spawned.lock().unwrap() = Some(child.id());
            cx.interrupt(cx.agent_id(), None)?;
            std::future::pending().await
        }
        .boxed()
    });
    let live: Arc<Mutex<Option<bool>>> = Arc::default();
    let seen = live.clone();
    let runs = policy(move |session| {
        let (child, seen) = (child.clone(), seen.clone());
        async move {
            let request = session.build_request().await?;
            let stepped = session.step(request, ONE).await;
            assert!(matches!(stepped, Err(Error::Interrupted)));
            let child = child.lock().unwrap().expect("the call spawned it");
            let live = session.cx().live_agents();
            *seen.lock().unwrap() = Some(live.iter().any(|agent| agent.id == child));
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("spawns", &["a"])]), runs).tool(spawns);
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    // "Either way, the sub-agents of every call have finished when this returns."
    assert_eq!(*live.lock().unwrap(), Some(false), "the call's sub-agent still runs");
}

/// Panicking with a value whose own drop panics leaves only a panic, which is the call's result.
#[tokio::test]
async fn a_tool_whose_panic_panics_when_dropped_fails_its_call() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let panics = tool("panics", |_, _| async { std::panic::panic_any(PanicsOnDrop) }.boxed());
    let agent = looping([calls("panics", &["a"]), Step::text("done")]).tool(panics);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "done");
    let history = common::brief_history(&handle.snapshot().history);
    assert!(history[2].contains("tool panicked: a panic with no message"), "{history:?}");
}

/// Returns an answer, and panics when it is dropped.
struct AnswersThenPanics(PanicsOnDrop);

#[async_trait]
impl Policy for AnswersThenPanics {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AnswersThenPanics".into()
    }

    async fn run(&self, _: &mut Session) -> harness_core::Result<Arc<Message>> {
        let _ = &self.0;
        Ok(Arc::new(Message::assistant("the answer")))
    }
}

#[tokio::test]
async fn a_policy_that_panics_when_dropped_keeps_its_result() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider([]), Arc::new(AnswersThenPanics(PanicsOnDrop)));
    let joined = harness.spawn(agent).execute().await.unwrap().join().await;
    assert_eq!(joined.map(|message| message.text()).ok().as_deref(), Some("the answer"));
}

/// The same, of the future its run returns.
struct AnswersInAFutureThatPanics;

impl Policy for AnswersInAFutureThatPanics {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AnswersInAFutureThatPanics".into()
    }

    fn run<'a: 'b, 's: 'b, 'b>(
        &'a self,
        _: &'s mut Session,
    ) -> BoxFuture<'b, harness_core::Result<Arc<Message>>>
    where
        Self: 'b,
    {
        let answers = async { Ok(Arc::new(Message::assistant("the answer"))) }.boxed();
        Box::pin(ReturnsThenPanics(answers, PanicsOnDrop))
    }
}

#[tokio::test]
async fn a_policy_whose_future_panics_when_dropped_keeps_its_result() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider([]), Arc::new(AnswersInAFutureThatPanics));
    let joined = harness.spawn(agent).execute().await.unwrap().join().await;
    assert_eq!(joined.unwrap().text(), "the answer");
}

/// Panics before it has a future to return.
struct PanicsAtOnce;

impl Policy for PanicsAtOnce {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PanicsAtOnce".into()
    }

    fn run<'a: 'b, 's: 'b, 'b>(
        &'a self,
        _: &'s mut Session,
    ) -> BoxFuture<'b, harness_core::Result<Arc<Message>>>
    where
        Self: 'b,
    {
        panic!("at once")
    }
}

#[tokio::test]
async fn a_policy_that_panics_before_it_returns_its_future_fails_its_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider([]), Arc::new(PanicsAtOnce));
    let joined = harness.spawn(agent).execute().await.unwrap().join().await;
    let Err(Error::AgentTaskFailed(error)) = joined else { panic!("{joined:?}") };
    assert_eq!(error, "policy panicked: at once");
}

/// The tokens of an agent are cancelled under a lock they share. `Cx::cancel_token` promises that a
/// task its waker runs may use its own token there, drop it, and take a new one.
#[test]
fn a_task_run_by_its_waker_may_drop_its_cancel_token_and_take_another() {
    on_a_thread("cancelling", || {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let started = Gate::new();
            let ran = Arc::new(AtomicBool::new(false));
            let (starts, runs_inline) = (started.clone(), ran.clone());
            let runs = policy(move |session| {
                let (starts, ran) = (starts.clone(), runs_inline.clone());
                async move {
                    let cx = session.cx().clone();
                    let task = async move {
                        let token = cx.cancel_token();
                        token.cancelled().await;
                        assert!(token.is_cancelled() && token.clone().child_token().is_cancelled());
                        drop(token);
                        let another = cx.cancel_token();
                        another.cancelled().await;
                        // The agent may have finished since.
                        let _ = cx.send(cx.agent_id(), text_content("from the waker"));
                        ran.store(true, SeqCst);
                    };
                    run_inline(task);
                    starts.hold().await;
                    session.recv().await.map(|_| unreachable!("nobody sends"))
                }
                .boxed()
            });
            let handle = harness.spawn(Agent::new(provider([]), runs)).execute().await.unwrap();
            started.reached().await;
            started.open();
            handle.cancel();
            let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
            assert!(matches!(joined, Err(Error::Cancelled)));
            assert!(ran.load(SeqCst), "it ran to its end as it was woken");
        });
    });
}

/// "User code fails alone. [...] the drops of users' values run with no lock of core's held [...].
/// A panic in one fails at most the call or agent it belongs to: every other waits, stops and
/// finishes as it would have."
#[test]
fn two_tools_whose_drops_panic_end_no_other_agent() {
    if !in_own_process("two_tools_whose_drops_panic_end_no_other_agent") {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let echo = policy(|session| {
            async move { Ok(Arc::new(Message::assistant(session.recv().await?.text()))) }.boxed()
        });
        let other = harness.spawn(Agent::new(provider([]), echo.clone())).execute().await.unwrap();
        let tool = |name: &'static str| {
            let held = PanicsOnDrop;
            tool(name, move |_, _| {
                let _ = &held;
                async { unreachable!("it is never called") }.boxed()
            })
        };
        let mut agent = Agent::new(provider([]), echo);
        for name in ["a", "b"] {
            agent = agent.tool(tool(name));
        }
        let id = harness.spawn(agent).execute().await.unwrap().id();
        // Only core holds the tools by the time the agent ends.
        harness.endpoint().send(id, text_content("finish")).unwrap();
        while harness.live_agents().len() > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        harness.endpoint().send(other.id(), text_content("still here")).unwrap();
        assert_eq!(other.join().await.unwrap().text(), "still here");
        harness.shutdown().await;
    });
}

/// A layer around anything, and a provider, whose drop panics.
struct Panicking(#[allow(dead_code, reason = "for its drop")] PanicsOnDrop);

impl Panicking {
    fn new() -> Arc<Self> {
        Arc::new(Self(PanicsOnDrop))
    }
}

#[async_trait]
impl<Op: Operation> Middleware<Op> for Panicking {
    async fn handle(&self, input: Op::In, next: Next<Op>) -> Result<Op::Out, Op::Error> {
        next.run(input).await
    }
}

impl Provider for Panicking {
    fn model(&self) -> &str {
        "panicking"
    }
    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let held = PanicsOnDrop;
        let done = ProviderEvent::Done {
            content: text_content("done"),
            stop: StopReason::EndTurn,
            usage: Usage::default(),
        };
        futures::stream::iter([done])
            .chain(futures::stream::poll_fn(move |_| {
                let _ = &held;
                Poll::Pending
            }))
            .boxed()
    }
}

#[async_trait]
impl Policy for Panicking {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Panicking".into()
    }
    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        common::ToolLoop.run(session).await
    }
}

/// Two of each thing an agent and a harness are given, so that a second would panic while the first
/// unwinds. An agent given up unspawned, one refused, one that ran and the harness are dropped.
#[test]
fn nothing_an_agent_or_a_harness_was_given_ends_the_process_as_it_is_dropped() {
    let name = "nothing_an_agent_or_a_harness_was_given_ends_the_process_as_it_is_dropped";
    if !in_own_process(name) {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let layered = || {
            let mut builder = Harness::builder(Arc::new(MemoryJournal::new()));
            for _ in 0..2 {
                builder = builder
                    .layer_spawn(Panicking::new())
                    .layer_model(Panicking::new())
                    .layer_context(Panicking::new())
                    .layer_tool(Panicking::new());
            }
            builder
        };
        drop(layered());
        let harness = layered().build();
        let given = || {
            let mut agent = Agent::new(Panicking::new(), Panicking::new());
            for name in ["a", "b"] {
                let held = PanicsOnDrop;
                agent = agent
                    .layer_spawn(Panicking::new())
                    .layer_model(Panicking::new())
                    .layer_context(Panicking::new())
                    .layer_tool(Panicking::new())
                    .tool(tool(name, move |_, _| {
                        let _ = &held;
                        async { unreachable!("it is never called") }.boxed()
                    }));
            }
            agent
        };
        drop(given());
        let twice = given().tool(tool("a", |_, _| async { unreachable!() }.boxed()));
        assert!(matches!(harness.spawn(twice).execute().await, Err(Error::InvalidTools(_))));
        let handle = harness.spawn(given()).prompt("go").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "done");
        harness.shutdown().await;
    });
}

/// Nobody joined the agent, so its handle is the last to hold its result.
#[tokio::test]
async fn an_unread_result_that_panics_when_dropped_fails_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let fails = policy(|_| {
        async { Err(std::io::Error::other(ErrorPanicsOnDrop(PanicsOnDrop)).into()) }.boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), fails)).execute().await.unwrap();
    harness.shutdown().await;
    drop(harness);
    drop(handle);
}
