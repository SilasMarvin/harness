//! Once an agent has finished nothing of it is published, and once a call has ended nothing more is
//! done for it, whoever keeps a part of it.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::task::Context;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use async_trait::async_trait;
use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::ONE;
use common::calls;
use common::looping;
use common::policy;
use common::provider;
use common::tool;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Executor;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Record;
use harness_core::TokioExecutor;
use harness_core::ToolError;
use harness_core::ToolSet;
use harness_core::ToolValue;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::Next;
use harness_core::middleware::Operation;
use harness_core::middleware::Spawn;
use harness_core::middleware::ToolCall;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "after_the_end.mark";
}

fn is_mark(events: &[Arc<Event>]) -> bool {
    matches!(&*events[0], Event::Custom(_))
}

fn done() -> harness_core::Result<Arc<Message>> {
    Ok(Arc::new(Message::assistant("done")))
}

/// The tags of the events left, once the harness has shut down.
async fn tags(events: &mut Events) -> Vec<String> {
    let mut tags = Vec::new();
    while let Ok(event) = events.recv().await {
        tags.push(event.tag().to_string());
    }
    tags
}

/// Fails the write of a [`Mark`] once it is let go.
struct FailsMarks {
    memory: Arc<MemoryJournal>,
    gate: Arc<Gate>,
}

#[async_trait]
impl Journal for FailsMarks {
    async fn append(&self, events: &[Arc<Event>]) -> harness_core::Result<()> {
        if is_mark(events) {
            self.gate.hold().await;
            return Err(Error::Journal("the disk is full".into()));
        }
        self.memory.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        self.memory.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        self.memory.agents()
    }
}

/// The writes of the dropped samples' replies are never made, as the one before them fails once the
/// policy has returned.
#[tokio::test]
async fn samples_whose_records_are_lost_fail_in_order_before_the_finish() {
    let (memory, gate) = (Arc::new(MemoryJournal::new()), Gate::new());
    let journal = FailsMarks { memory: memory.clone(), gate: gate.clone() };
    let harness = Harness::builder(Arc::new(journal)).build();
    let mut events = harness.subscribe(common::cap(100));
    let policy = policy(move |session| {
        let gate = gate.clone();
        async move {
            let request = session.build_request().await?;
            let cx = session.cx().clone();
            let record = tokio::spawn(async move { cx.record(&Mark).await });
            gate.reached().await;
            for _ in 0..4 {
                assert!(common::drop_after(20, session.sample(request.clone())).await.is_none());
            }
            tokio::spawn(async move {
                common::yields().await;
                gate.open();
                assert!(record.await.unwrap().is_err());
            });
            done()
        }
        .boxed()
    });
    let agent = Agent::new(provider((0..4).map(|_| Step::text("sampled"))), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::Journal(_))));
    harness.shutdown().await;
    let (mut failed, mut last) = (Vec::new(), None);
    while let Ok(event) = events.recv().await {
        if let Event::ModelCallFailed(call) = &*event {
            failed.push(call.call);
        }
        last = Some(event);
    }
    assert_eq!(failed, [1, 2, 3, 4]);
    assert_eq!(last.unwrap().tag(), "agent_finished");
}

/// A policy that drops an interrupted call while its report waits behind another write and lets the
/// writes go on. Then it waits for a delivery if `waits`, else it ends.
fn drops_an_interrupted_call(gate: Arc<Gate>, waits: bool) -> Arc<dyn Policy> {
    policy(move |session| {
        let gate = gate.clone();
        async move {
            let request = session.build_request().await?;
            let cx = session.cx().clone();
            let recorder = cx.clone();
            let mut record = Box::pin(async move { recorder.record(&Mark).await });
            assert!(futures::poll!(record.as_mut()).is_pending());
            gate.reached().await;
            {
                let mut call = Box::pin(session.call(request));
                for _ in 0..20 {
                    assert!(futures::poll!(call.as_mut()).is_pending());
                    tokio::task::yield_now().await;
                }
                cx.interrupt(cx.agent_id(), None);
                for _ in 0..5 {
                    assert!(
                        futures::poll!(call.as_mut()).is_pending(),
                        "its report is not written"
                    );
                    tokio::task::yield_now().await;
                }
            }
            drop(record);
            let open = async move {
                common::yields().await;
                gate.open();
            };
            tokio::spawn(open);
            if waits { session.recv().await.map(|_| unreachable!()) } else { done() }
        }
        .boxed()
    })
}

fn stalls() -> Step {
    Step::text("partial and more").stall_after("partial".len())
}

fn holds_marks() -> (Harness, Arc<Gate>) {
    let gate = Gate::new();
    let hold = gate.clone();
    let journal = FaultyJournal::new(&Arc::new(MemoryJournal::new()), move |_, events| {
        is_mark(events).then(|| Fault::Hold(hold.clone()))
    });
    (Harness::builder(journal).build(), gate)
}

#[tokio::test]
async fn a_dropped_call_fails_before_the_finish_that_follows_its_report() {
    let (harness, gate) = holds_marks();
    let mut events = harness.subscribe(common::cap(100));
    let agent = Agent::new(provider([stalls()]), drops_an_interrupted_call(gate, false));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;
    let seen = tags(&mut events).await;
    assert_eq!(seen[seen.len() - 2..], ["model_call_failed", "agent_finished"], "{seen:?}");
}

#[tokio::test]
async fn a_dropped_call_fails_once_its_report_is_written_though_nothing_else_is() {
    let (harness, gate) = holds_marks();
    let mut events = harness.subscribe(common::cap(100));
    let agent = Agent::new(provider([stalls()]), drops_an_interrupted_call(gate, true));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let failed =
        async { while !matches!(&*events.recv().await.unwrap(), Event::ModelCallFailed(_)) {} };
    tokio::time::timeout(common::SOON, failed).await.expect("nobody is told that it failed");
    handle.cancel();
    assert!(handle.join().await.is_err());
}

/// Also when the finish could not be written.
/// The journal fails the spawn, and takes the finish that follows it.
#[tokio::test]
async fn what_was_sent_to_a_spawn_that_failed_is_dropped_before_its_finish() {
    let fails = |append, _: &[Arc<Event>]| (append == 1).then_some(Fault::Fail);
    let journal = FaultyJournal::new(&Arc::default(), fails);
    let harness = Harness::builder(journal).build();
    let mut events = harness.subscribe(NonZeroUsize::new(16).unwrap());
    let reservation = harness.reserve_inbox();
    harness.endpoint().send(reservation.id(), text_content("never read")).unwrap();
    let spawned = harness.spawn(looping([])).inbox(&reservation).execute().await;
    assert!(matches!(spawned.err(), Some(Error::Journal(_))));
    harness.shutdown().await;
    assert_eq!(tags(&mut events).await, ["delivery_dropped", "agent_finished"]);
}

/// Such a delivery is of no run of the agent.
#[tokio::test]
async fn a_resume_that_failed_publishes_only_what_it_dropped() {
    let (memory, gate) = (Arc::new(MemoryJournal::new()), Gate::new());
    let hold = gate.clone();
    let holds = move |append, _: &[Arc<Event>]| (append == 3).then(|| Fault::Hold(hold.clone()));
    let harness = Harness::builder(FaultyJournal::new(&memory, holds)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(16).unwrap());
    let ends = || Agent::new(provider([]), policy(|_| async { done() }.boxed()));
    let handle = harness.spawn(ends()).execute().await.unwrap();
    handle.join().await.unwrap();
    let resumed = harness.resume(handle.id(), ends()).execute();
    let fails = async {
        gate.reached().await;
        harness.endpoint().send(handle.id(), text_content("never read")).unwrap();
        memory.fail_after(0);
        gate.open();
    };
    let resumed = futures::join!(resumed, fails).0;
    assert!(matches!(resumed.err(), Some(Error::Journal(_))));
    harness.shutdown().await;
    let published = tags(&mut events).await;
    assert_eq!(published, ["agent_spawned", "agent_finished", "delivery_dropped"]);
}

#[tokio::test]
async fn an_agent_that_has_finished_emits_nothing() {
    for fails in [false, true] {
        let journal = FaultyJournal::new(&Arc::new(MemoryJournal::new()), move |_, events| {
            let finish = matches!(&*events[0], Event::AgentFinished(_));
            (fails && finish).then_some(Fault::Fail)
        });
        let harness = Harness::builder(journal).build();
        let mut events = harness.subscribe(common::cap(100));
        let kept = Arc::new(Mutex::new(None::<Cx>));
        let keep = kept.clone();
        let keeps = policy(move |session| {
            let cx = session.cx().clone();
            assert!(cx.emit(&Mark).is_ok());
            *keep.lock().unwrap() = Some(cx);
            async { done() }.boxed()
        });
        let handle = harness.spawn(Agent::new(provider([]), keeps)).execute().await.unwrap();
        assert_eq!(handle.join().await.is_err(), fails);
        let cx = kept.lock().unwrap().take().unwrap();
        assert!(matches!(cx.emit(&Mark), Err(Error::Closed)));
        harness.shutdown().await;
        let seen = tags(&mut events).await;
        assert_eq!(seen.iter().filter(|tag| *tag == "custom").count(), 1, "{seen:?}");
        assert_eq!(seen.last().unwrap() == "agent_finished", !fails, "{seen:?}");
    }
}

/// `Error::Closed` names what returns it once an agent has finished, and what else its `Cx` does.
#[tokio::test]
async fn what_the_cx_of_a_finished_agent_still_does() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let kept = Arc::new(Mutex::new(None::<Cx>));
    let keep = kept.clone();
    let keeps = policy(move |session| {
        *keep.lock().unwrap() = Some(session.cx().clone());
        async { done() }.boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), keeps)).execute().await.unwrap();
    handle.join().await.unwrap();
    let cx = kept.lock().unwrap().take().unwrap();
    let endpoint = harness.endpoint();

    assert!(matches!(cx.record(&Mark).await, Err(Error::Closed)));
    assert!(matches!(cx.emit(&Mark), Err(Error::Closed)));
    let asked = cx.request(endpoint.id(), text_content("late"), Duration::MAX).await;
    assert!(matches!(asked, Err(Error::Closed)), "{asked:?}");
    assert!(matches!(cx.wait_for_delivery().await, Err(Error::Closed)));
    assert!(endpoint.try_recv().unwrap().is_none(), "the request was not sent");

    cx.send(endpoint.id(), text_content("late")).unwrap();
    assert_eq!(endpoint.recv().await.unwrap().text(), "late");
    cx.reserve_inbox_at(AgentId::new()).unwrap();
    let detached = cx.spawn(looping([Step::text("on its own")]), Lifetime::Detached).prompt("go");
    let detached = detached.execute().await.unwrap();
    assert_eq!(detached.join().await.unwrap().text(), "on its own");

    let spawned = cx.spawn(looping([]), Lifetime::Agent).execute().await;
    assert!(matches!(spawned, Err(Error::Cancelled)), "{:?}", spawned.err());
    let tools = Arc::new(ToolSet::new(vec![common::ok_tool()]).unwrap());
    let invoked = cx.invoke_tool(tools, "ok", serde_json::json!({})).await;
    assert!(matches!(invoked, Err(ToolError::Cancelled(_))), "{invoked:?}");
    let me = cx.agent_id();
    for own in [cx.close_inbox(me), cx.cancel(me), cx.interrupt(me, None).await.map(drop)] {
        assert!(matches!(own, Err(Error::Unreachable(id)) if id == me), "{own:?}");
    }
    harness.shutdown().await;
}

/// Emits a [`Mark`] each time it is woken.
struct Emits(Mutex<Option<Cx>>, Mutex<Vec<bool>>);

impl Wake for Emits {
    fn wake(self: Arc<Self>) {
        if let Some(cx) = &*self.0.lock().unwrap() {
            self.1.lock().unwrap().push(cx.emit(&Mark).is_ok());
        }
    }
}

#[tokio::test]
async fn nothing_is_emitted_by_whoever_is_woken_with_the_finish() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let emits = Arc::new(Emits(Mutex::new(None), Mutex::default()));
    let keep = emits.clone();
    let gate = Gate::new();
    let hold = gate.clone();
    let keeps = policy(move |session| {
        *keep.0.lock().unwrap() = Some(session.cx().clone());
        let hold = hold.clone();
        async move {
            hold.hold().await;
            done()
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), keeps)).execute().await.unwrap();
    gate.reached().await;
    let mut events = harness.subscribe(common::cap(100));
    let waker = Waker::from(emits.clone());
    assert!(events.next().poll_unpin(&mut Context::from_waker(&waker)).is_pending());
    gate.open();
    handle.join().await.unwrap();
    assert_eq!(*emits.1.lock().unwrap(), [false]);
    emits.0.lock().unwrap().take();
}

type Kept<Op> = Arc<Mutex<Option<(<Op as Operation>::In, Next<Op>)>>>;

/// Keeps what it is to run of its first call, and fails that.
struct Keeps<Op: Operation>(Kept<Op>, AtomicUsize);

impl<Op: Operation> Keeps<Op> {
    fn new() -> (Arc<Self>, Kept<Op>) {
        let kept = Kept::<Op>::default();
        (Arc::new(Self(kept.clone(), AtomicUsize::new(0))), kept)
    }
}

#[async_trait]
impl<Op: Operation<Error: From<Error>>> Middleware<Op> for Keeps<Op> {
    async fn handle(&self, input: Op::In, next: Next<Op>) -> Result<Op::Out, Op::Error> {
        if self.1.fetch_add(1, SeqCst) > 0 {
            return next.run(input).await;
        }
        *self.0.lock().unwrap() = Some((input, next));
        Err(Error::Failed("kept".into()).into())
    }
}

#[tokio::test]
async fn a_model_call_that_has_ended_is_not_sent() {
    let (layer, kept) = Keeps::<ModelCall>::new();
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).layer_model(layer).build();
    let mut events = harness.subscribe(common::cap(100));
    let policy = policy(move |session| {
        let kept = kept.clone();
        async move {
            let request = session.build_request().await?;
            assert!(matches!(session.call(request.clone()).await, Err(Error::Failed(_))));
            let (late, next) = kept.lock().unwrap().take().unwrap();
            assert!(matches!(next.run(late).await, Err(Error::Cancelled)));
            session.call(request).await.map(|outcome| outcome.message)
        }
        .boxed()
    });
    let provider = provider([Step::text("sent once")]);
    let agent = Agent::new(provider.clone(), policy);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "sent once");
    assert_eq!(provider.calls(), 1);
    harness.shutdown().await;
    let seen = tags(&mut events).await;
    assert_eq!(seen.iter().filter(|tag| *tag == "model_attempt_started").count(), 1, "{seen:?}");
}

#[tokio::test]
async fn a_tool_call_that_has_ended_does_not_run_its_tool() {
    let (layer, kept) = Keeps::<ToolCall>::new();
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).layer_tool(layer).build();
    let ran = Arc::new(AtomicUsize::new(0));
    let runs = ran.clone();
    let act = tool("act", move |_, _| {
        runs.fetch_add(1, SeqCst);
        async { Ok(ToolValue::text("acted")) }.boxed()
    });
    let policy = policy(move |session| {
        let kept = kept.clone();
        async move {
            let request = session.build_request().await?;
            session.step(request, ONE).await?;
            let (late, next) = kept.lock().unwrap().take().unwrap();
            assert!(matches!(next.run(late).await, Err(ToolError::Cancelled(_))));
            done()
        }
        .boxed()
    });
    let agent = Agent::new(provider([calls("act", &["a"])]), policy).tool(act);
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    assert_eq!(ran.load(SeqCst), 0);
}

/// Runs each task as far as it goes before whoever starts it goes on.
struct RunsAtOnce;

impl Executor for RunsAtOnce {
    fn spawn(&self, mut task: BoxFuture<'static, ()>) {
        if (&mut task).now_or_never().is_none() {
            TokioExecutor.spawn(task);
        }
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        TokioExecutor.sleep(duration)
    }
}

#[tokio::test]
async fn a_spawn_that_has_ended_starts_no_agent() {
    let executors: [Arc<dyn Executor>; 2] = [Arc::new(TokioExecutor), Arc::new(RunsAtOnce)];
    for executor in executors {
        let (layer, kept) = Keeps::<Spawn>::new();
        let journal = Arc::new(MemoryJournal::new());
        let harness =
            Harness::builder(journal.clone()).layer_spawn(layer).executor(executor).build();
        let spawned = harness.spawn(looping([Step::text("never")])).prompt("go").execute().await;
        assert!(matches!(spawned, Err(Error::Failed(_))));
        let (late, next) = kept.lock().unwrap().take().unwrap();
        let late: harness_core::Result<AgentHandle> = next.run(late).await;
        assert!(matches!(late, Err(Error::Cancelled)));
        assert!(journal.records().is_empty());
    }
}

/// The write of any of an agent's events fails, having kept them or not.
#[tokio::test]
async fn a_model_call_ends_with_one_event_and_counts_if_it_completed_whichever_write_fails() {
    let used = |input_tokens| harness_core::Usage { input_tokens, ..Default::default() };
    for (failing, kept) in (2..=9).flat_map(|append| [(append, true), (append, false)]) {
        let journal = FaultyJournal::new(&Arc::new(MemoryJournal::new()), move |append, _| {
            let fault = if kept { Fault::FailOnceStored } else { Fault::Fail };
            (append == failing).then_some(fault)
        });
        let harness = Harness::builder(journal.clone()).build();
        let mut events = harness.subscribe(common::cap(100));
        let samples_first = policy(|session| {
            async move {
                let request = session.build_request().await?;
                let sampled = session.sample(request).await?;
                session.append_reply(sampled).await?;
                session.push(Message::user("next")).await?;
                let request = session.build_request().await?;
                session.step(request, ONE).await?;
                let request = session.build_request().await?;
                Ok(session.call(request).await?.message)
            }
            .boxed()
        });
        let steps = [
            Step::text("sampled").usage(used(1)),
            calls("ok", &["a", "b"]).usage(used(2)),
            Step::text("done").usage(used(4)),
        ];
        let agent = Agent::new(provider(steps), samples_first).tool(common::ok_tool());
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        let failed = matches!(handle.join().await, Err(Error::Journal(_)));
        assert!(failed, "append {failing} of {}", journal.appends());
        harness.shutdown().await;
        let (mut running, mut completed) = (Vec::new(), 0);
        while let Ok(event) = events.recv().await {
            match &*event {
                Event::ModelCallStarted(started) => running.push(started.call),
                Event::ModelCallCompleted(ended) => {
                    assert_eq!(running.pop(), Some(ended.call));
                    completed += ended.usage.input_tokens;
                }
                Event::ModelCallFailed(ended) => assert_eq!(running.pop(), Some(ended.call)),
                _ => {}
            }
        }
        assert!(running.is_empty(), "append {failing}: {running:?} did not end");
        assert_eq!(handle.usage().tokens, used(completed), "append {failing}");
    }
}
