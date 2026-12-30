//! Helpers for harness-core tests: policies and tools from closures, tools with unusual behavior, a
//! journal and an executor that make trouble, and checks of what a run leaves. General-purpose
//! helpers live in `harness-testing`.

// Helpers here are used across multiple `tests/*.rs` binaries; per-test
// compilations only see the subset they import. Silence the spurious
// "never used" warnings rather than scatter `#[allow(dead_code)]` on each item.
#![allow(dead_code)]

use std::cell::Cell;
use std::future::Future;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Executor;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolError;
use harness_core::ToolSpec;
use harness_core::ToolUse;
use harness_core::ToolValue;
use harness_core::Usage;
use harness_core::event::CustomEvent;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::Operation;
use harness_core::render_text;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::check_tool_pairing;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Semaphore;

/// The error result of a tool call a shutdown stopped, or a resume found unanswered.
pub const UNKNOWN_OUTCOME: &str =
    "unknown outcome: the process stopped while this call ran; it may or may not have taken effect";

/// Calls the model and dispatches tool calls, at most 16 at a time, until the model answers.
pub struct ToolLoop;

#[async_trait]
impl Policy for ToolLoop {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ToolLoop".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        ToolLoopAt(NonZeroUsize::new(16).unwrap()).run(session).await
    }
}

/// Calls the model and dispatches tool calls, at most the given number at a time, until the model
/// answers.
pub struct ToolLoopAt(pub NonZeroUsize);

#[async_trait]
impl Policy for ToolLoopAt {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ToolLoopAt".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        loop {
            let request = session.build_request().await?;
            let outcome = session.step(request, self.0).await?;
            if outcome.stop == StopReason::EndTurn {
                return Ok(outcome.message);
            }
        }
    }
}

pub struct PanicTool;

#[async_trait::async_trait]
impl harness_core::DynTool for PanicTool {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "boom".into(),
            description: "Panic.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(
        &self,
        _input: serde_json::Value,
        _cx: harness_core::Cx,
    ) -> harness_core::Result<ToolValue, ToolError> {
        panic!("intentional panic for test");
    }
}

pub struct SlowTool {
    pub delay: std::time::Duration,
}

#[async_trait::async_trait]
impl harness_core::DynTool for SlowTool {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "slow".into(),
            description: "Sleep, then return.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(
        &self,
        _input: serde_json::Value,
        _cx: harness_core::Cx,
    ) -> harness_core::Result<ToolValue, ToolError> {
        tokio::time::sleep(self.delay).await;
        Ok(ToolValue::text("done"))
    }
}

type PolicyRun = dyn for<'a> Fn(&'a mut Session) -> BoxFuture<'a, harness_core::Result<Arc<Message>>>
    + Send
    + Sync;

struct PolicyFn(Box<PolicyRun>);

#[async_trait]
impl Policy for PolicyFn {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PolicyFn".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        (self.0)(session).await
    }
}

pub const ONE: NonZeroUsize = NonZeroUsize::MIN;

/// A policy that does what `run` does.
pub fn policy(
    run: impl for<'a> Fn(&'a mut Session) -> BoxFuture<'a, harness_core::Result<Arc<Message>>>
    + Send
    + Sync
    + 'static,
) -> Arc<dyn Policy> {
    Arc::new(PolicyFn(Box::new(run)))
}

type ToolRun = dyn Fn(Value, Cx) -> BoxFuture<'static, Result<ToolValue, ToolError>> + Send + Sync;

struct ToolFn {
    name: &'static str,
    run: Box<ToolRun>,
}

#[async_trait]
impl DynTool for ToolFn {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "Does what the test wants.".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, input: Value, cx: Cx) -> Result<ToolValue, ToolError> {
        (self.run)(input, cx).await
    }
}

/// A tool that does what `run` does.
pub fn tool(
    name: &'static str,
    run: impl Fn(Value, Cx) -> BoxFuture<'static, Result<ToolValue, ToolError>> + Send + Sync + 'static,
) -> Arc<dyn DynTool> {
    Arc::new(ToolFn { name, run: Box::new(run) })
}

/// A tool named `ok` that returns `ok`.
pub fn ok_tool() -> Arc<dyn DynTool> {
    tool("ok", |_, _| async { Ok(ToolValue::text("ok")) }.boxed())
}

/// A step that calls the tool `name` once for each of `ids`.
pub fn calls(name: &str, ids: &[&str]) -> Step {
    Step::tool_uses(ids.iter().map(|id| (id.to_string(), name.to_string(), json!({}))))
}

pub fn provider(steps: impl IntoIterator<Item = Step>) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(steps))
}

/// An agent that runs a [`ToolLoop`] over `steps`.
pub fn looping(steps: impl IntoIterator<Item = Step>) -> Agent {
    Agent::new(provider(steps), Arc::new(ToolLoop))
}

/// A policy that waits for one delivery.
pub fn waiting() -> Arc<dyn Policy> {
    policy(|session| {
        async move { session.recv().await.map(|_| Arc::new(Message::assistant("received"))) }
            .boxed()
    })
}

/// Run test `name` of the calling file in a process of its own, since what it guards against ends
/// the process. Returns whether this is that process, which is to run the test.
pub fn in_own_process(name: &str) -> bool {
    const CHILD: &str = "HARNESS_CORE_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    let last: Vec<&str> = error.lines().rev().take(3).collect();
    assert!(output.status.success(), "{}: {last:?}", output.status);
    false
}

/// Fails every operation it wraps with a clone of its error.
pub struct FailsWith(pub Error);

#[async_trait]
impl<Op: Operation<Error = Error>> Middleware<Op> for FailsWith {
    async fn handle(&self, _: Op::In, _: Next<Op>) -> harness_core::Result<Op::Out> {
        Err(self.0.clone())
    }
}

/// A task that whoever wakes it polls.
struct Inline(Mutex<Option<BoxFuture<'static, ()>>>);

impl Wake for Inline {
    fn wake(self: Arc<Self>) {
        let mut future = self.0.lock().unwrap();
        let waker = Waker::from(self.clone());
        let polled = future.as_mut().map(|f| f.poll_unpin(&mut Context::from_waker(&waker)));
        if polled.is_some_and(|poll| poll.is_ready()) {
            *future = None;
        }
    }
}

/// Run `task`, and poll it on the spot whenever it is woken.
pub fn run_inline(task: impl Future<Output = ()> + Send + 'static) {
    Arc::new(Inline(Mutex::new(Some(task.boxed())))).wake();
}

/// Holds whoever reaches it until it is opened.
pub struct Gate {
    reached: Semaphore,
    open: Semaphore,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { reached: Semaphore::new(0), open: Semaphore::new(0) })
    }

    pub async fn hold(&self) {
        self.reached.add_permits(1);
        self.open.acquire().await.expect("a gate is never closed").forget();
    }

    /// Wait until something is held.
    pub async fn reached(&self) {
        self.reached.acquire().await.expect("a gate is never closed").forget();
    }

    /// Let one through.
    pub fn open(&self) {
        self.open.add_permits(1);
    }
}

/// What happens to an append.
pub enum Fault {
    /// It fails and stores nothing.
    Fail,
    /// It stores its events and reports a failure.
    FailOnceStored,
    /// It is held before it stores its events.
    Hold(Arc<Gate>),
    /// It is held once its events are stored.
    HoldOnceStored(Arc<Gate>),
}

type Faults = dyn Fn(usize, &[Arc<Event>]) -> Option<Fault> + Send + Sync;

/// A [`MemoryJournal`] whose appends go wrong as `faults` says, given an append's number, from 1,
/// and its events.
pub struct FaultyJournal {
    pub memory: Arc<MemoryJournal>,
    appends: AtomicUsize,
    faults: Box<Faults>,
}

impl FaultyJournal {
    pub fn new(
        memory: &Arc<MemoryJournal>,
        faults: impl Fn(usize, &[Arc<Event>]) -> Option<Fault> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let appends = AtomicUsize::new(0);
        Arc::new(Self { memory: memory.clone(), appends, faults: Box::new(faults) })
    }

    /// How many appends have been made.
    pub fn appends(&self) -> usize {
        self.appends.load(SeqCst)
    }
}

#[async_trait]
impl Journal for FaultyJournal {
    async fn append(&self, events: &[Arc<Event>]) -> harness_core::Result<()> {
        let failure = || Err(Error::Journal("the append failed".into()));
        let number = self.appends.fetch_add(1, SeqCst) + 1;
        match (self.faults)(number, events) {
            None => self.memory.append(events).await,
            Some(Fault::Fail) => failure(),
            Some(Fault::FailOnceStored) => {
                self.memory.append(events).await?;
                failure()
            }
            Some(Fault::Hold(gate)) => {
                gate.hold().await;
                self.memory.append(events).await
            }
            Some(Fault::HoldOnceStored(gate)) => {
                self.memory.append(events).await?;
                gate.hold().await;
                Ok(())
            }
        }
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        self.memory.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        self.memory.agents()
    }
}

pub fn starts(events: &[Arc<Event>]) -> bool {
    matches!(&*events[0], Event::AgentSpawned(_))
}

/// `events` in short, one entry each, without the telemetry.
pub fn brief(events: &[Arc<Event>]) -> Vec<String> {
    events.iter().filter(|event| event.is_durable()).map(|event| brief_event(event)).collect()
}

fn brief_event(event: &Event) -> String {
    match event {
        Event::MessageAppended(appended) => brief_message(&appended.message),
        Event::AgentSpawned(spawned) if spawned.resumed => "resumed".into(),
        Event::AgentFinished(finished) => match finished.cancel_cause {
            Some(cause) => format!("finished {cause:?}"),
            None => "finished".into(),
        },
        event => event.tag().into(),
    }
}

/// `message` in short: its role, its text and what it calls or answers.
pub fn brief_message(message: &Message) -> String {
    let mut brief = format!("{:?}", message.role).to_lowercase();
    if message.role != Role::Tool && !message.text().is_empty() {
        brief += &format!(" {:?}", message.text());
    }
    for tool_use in message.tool_uses() {
        brief += &format!(" calls {}", tool_use.id);
    }
    for result in message.content.iter().filter_map(|block| block.as_tool_result()) {
        brief += &format!(" {}={:?}", result.id, render_text(&result.content));
    }
    brief
}

pub fn brief_history(history: &[Arc<Message>]) -> Vec<String> {
    history.iter().map(|message| brief_message(message)).collect()
}

/// The history `journal` holds of `agent`.
pub async fn journaled(journal: &MemoryJournal, agent: AgentId) -> Vec<Arc<Message>> {
    let records: Vec<Record> = journal.load(agent).try_collect().await.expect("it loads");
    harness_core::history(records).expect("the journal replays")
}

/// Shut `harness` down and check what it leaves: nothing runs, and each agent that started has
/// finished, last, with a valid history that answers every call.
pub async fn check_settled(harness: &Harness, journal: &MemoryJournal) {
    check_settled_after(0, harness, journal).await;
}

/// The same for a journal whose agent stopped without a finish `crashes` times.
pub async fn check_settled_after(crashes: usize, harness: &Harness, journal: &MemoryJournal) {
    harness.shutdown().await;
    assert!(harness.live_agents().is_empty());
    let mut agents: Vec<AgentId> = Vec::new();
    for agent in journal.records().iter().filter_map(|record| record.event.agent()) {
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    for agent in agents {
        let events = journal.events_of(agent);
        let brief = brief(&events);
        let (mut running, mut open) = (false, 0);
        for event in &events {
            match &**event {
                Event::AgentSpawned(_) => {
                    open += usize::from(std::mem::replace(&mut running, true))
                }
                Event::AgentFinished(_) => {
                    assert!(std::mem::replace(&mut running, false), "{brief:?}")
                }
                _ => assert!(running, "{brief:?}"),
            }
        }
        assert_eq!(open, crashes, "{brief:?}");
        assert!(!running, "left open: {brief:?}");
        let history = journaled(journal, agent).await;
        check_tool_pairing(&history).unwrap_or_else(|why| panic!("{why}: {brief:?}"));
    }
}

/// Poll `future` at most `polls` times, letting other tasks run after each, and drop it if it has
/// not ended by then.
pub async fn drop_after<T>(polls: usize, future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    for _ in 0..polls {
        if let Poll::Ready(output) = futures::poll!(future.as_mut()) {
            return Some(output);
        }
        tokio::task::yield_now().await;
    }
    None
}

/// Far longer than anything here takes that does not wait forever.
pub const SOON: Duration = Duration::from_secs(5);

/// What `run` returns, or a failure if it takes too long, as when its thread is deadlocked.
pub fn on_a_thread<T: Send + 'static>(what: &str, run: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(run()));
    match rx.recv_timeout(SOON * 3) {
        Ok(output) => output,
        Err(error) => panic!("{what}: {error}"),
    }
}

/// The capacity of a subscription.
pub fn cap(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

/// Suspend a few times.
pub async fn yields() {
    for _ in 0..2 {
        tokio::task::yield_now().await;
    }
}

/// Replaces the history once, taking several polls.
pub struct Compacts(AtomicBool);

impl Compacts {
    /// Replaces it if `once`, and never otherwise.
    pub fn new(once: bool) -> Self {
        Self(AtomicBool::new(!once))
    }
}

#[async_trait]
impl Middleware<ContextUpdate> for Compacts {
    async fn handle(
        &self,
        req: ContextUpdateReq,
        _: Next<ContextUpdate>,
    ) -> harness_core::Result<Vec<Arc<Message>>> {
        yields().await;
        if self.0.swap(true, SeqCst) {
            return Ok(req.history);
        }
        Ok(vec![Arc::new(Message::user("compacted"))])
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "mark";
}

fn reply() -> Outcome {
    let tool_use = ToolUse { id: "elsewhere".into(), name: "ok".into(), input: json!({}) };
    let message = Message::new(Role::Assistant, vec![Block::from(tool_use)]);
    Outcome::new(Arc::new(message), StopReason::ToolUse, Usage::default())
}

/// The async methods a policy can call and drop.
pub const OPERATIONS: [&str; 11] = [
    "push",
    "checkpoint_context",
    "build_request",
    "call",
    "append_reply",
    "sample",
    "step",
    "dispatch",
    "recv",
    "wait_for_delivery",
    "record",
];

/// Run `operation` of `session`, dropped after `polls` polls. Whether it returned.
pub async fn operate(
    session: &mut Session,
    operation: &str,
    polls: usize,
) -> harness_core::Result<bool> {
    let request = session.build_request();
    if operation == "build_request" {
        return drop_after(polls, request).await.transpose().map(|request| request.is_some());
    }
    let request = request.await?;
    let summary = vec![Arc::new(Message::user("summary"))];
    let cx = session.cx().clone();
    if operation == "dispatch" {
        session.call(request.clone()).await?;
    }
    let returned = match operation {
        "push" => drop_after(polls, session.push(Message::user("pushed"))).await,
        "checkpoint_context" => drop_after(polls, session.checkpoint_context(summary)).await,
        "call" => drop_after(polls, session.call(request)).await.map(|r| r.map(drop)),
        "append_reply" => drop_after(polls, session.append_reply(reply())).await,
        "sample" => drop_after(polls, session.sample(request)).await.map(|r| r.map(drop)),
        "step" => drop_after(polls, session.step(request, ONE)).await.map(|r| r.map(drop)),
        "dispatch" => drop_after(polls, session.dispatch(ONE)).await,
        "recv" => drop_after(polls, session.recv()).await.map(|r| r.map(drop)),
        "wait_for_delivery" => drop_after(polls, cx.wait_for_delivery()).await,
        "record" => drop_after(polls, cx.record(&Mark)).await,
        _ => unreachable!(),
    };
    returned.transpose().map(|returned| returned.is_some())
}

/// Runs each task on a thread of its own. Waking a task polls it before the wake returns, unless
/// that takes long, as when the poll needs a lock the waker holds. So whatever a change wakes sees
/// the rest of it still to come.
pub struct Eager;

struct EagerTask {
    state: Mutex<EagerState>,
    changed: Condvar,
}

#[derive(Default)]
struct EagerState {
    woken: bool,
    /// Polls that began, and that ended.
    begun: u64,
    ended: u64,
    done: bool,
}

thread_local! {
    /// The task this thread runs.
    static RUNS: Cell<*const EagerTask> = const { Cell::new(std::ptr::null()) };
}

impl Wake for EagerTask {
    fn wake(self: Arc<Self>) {
        let mut state = self.state.lock().unwrap();
        state.woken = true;
        self.changed.notify_all();
        if RUNS.get() == Arc::as_ptr(&self) {
            return;
        }
        let poll = state.begun + 1;
        let waits = |state: &mut EagerState| !state.done && state.ended < poll;
        let _ = self.changed.wait_timeout_while(state, Duration::from_millis(10), waits).unwrap();
    }
}

impl Executor for Eager {
    fn spawn(&self, mut future: BoxFuture<'static, ()>) {
        std::thread::spawn(move || {
            let state = EagerState { woken: true, ..EagerState::default() };
            let task = Arc::new(EagerTask { state: Mutex::new(state), changed: Condvar::new() });
            RUNS.set(Arc::as_ptr(&task));
            let waker = Waker::from(task.clone());
            loop {
                let mut state = task.state.lock().unwrap();
                while !std::mem::take(&mut state.woken) {
                    state = task.changed.wait(state).unwrap();
                }
                state.begun += 1;
                drop(state);
                let mut context = Context::from_waker(&waker);
                let poll = catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(&mut context)));
                let mut state = task.state.lock().unwrap();
                state.ended += 1;
                state.done = !matches!(poll, Ok(Poll::Pending));
                task.changed.notify_all();
                if state.done {
                    drop(state);
                    return;
                }
            }
        });
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        let (done, slept) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            std::thread::sleep(duration);
            let _ = done.send(());
        });
        async { _ = slept.await }.boxed()
    }
}
