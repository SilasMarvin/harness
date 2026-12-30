//! An executor that drops tasks, as a Tokio runtime does when it shuts down: whatever task is lost,
//! nobody waits forever.

mod common;

use std::future::Future;
use std::future::poll_fn;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::task::Poll;
use std::time::Duration;

use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::calls;
use common::check_settled;
use common::looping;
use common::ok_tool;
use common::policy;
use common::provider;
use common::tool;
use common::yields;
use futures::FutureExt;
use futures::future::BoxFuture;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Executor;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Role;
use harness_core::TokioExecutor;
use harness_core::ToolValue;
use harness_core::event::CustomEvent;
use harness_testing::MemoryJournal;
use harness_testing::Step;

/// Runs tasks on Tokio, but drops the `lost`th, from 0, when it has been polled `polls` times.
struct Loses {
    lost: usize,
    polls: usize,
    spawned: AtomicUsize,
}

impl Executor for Loses {
    fn spawn(&self, mut task: BoxFuture<'static, ()>) {
        if self.spawned.fetch_add(1, SeqCst) != self.lost {
            return TokioExecutor.spawn(task);
        }
        let mut left = self.polls;
        TokioExecutor.spawn(Box::pin(async move {
            poll_fn(|cx| {
                if left == 0 {
                    return Poll::Ready(());
                }
                left -= 1;
                // Polled on, so that it is lost wherever it waits.
                cx.waker().wake_by_ref();
                task.poll_unpin(cx)
            })
            .await;
        }));
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        TokioExecutor.sleep(duration)
    }
}

/// More tasks than a run here has.
const TASKS: usize = 10;

fn spawning() -> Agent {
    let task = tool("task", |_, cx| {
        async move {
            yields().await;
            let child = looping([calls("ok", &["b"]), Step::text("sub")]).tool(ok_tool());
            let child = cx.spawn(child, Lifetime::Call).prompt("sub").execute().await?;
            Ok(ToolValue::text(child.join().await?.text()))
        }
        .boxed()
    });
    looping([calls("task", &["a"]), Step::text("done")]).tool(task)
}

async fn returns<T>(what: &str, future: impl Future<Output = T>) -> T {
    let returned = tokio::time::timeout(Duration::from_secs(10), future).await;
    returned.unwrap_or_else(|_| panic!("{what} never returns"))
}

#[tokio::test]
async fn a_run_that_loses_a_task_ends() {
    for resumes in [false, true] {
        let mut lost_one = 0;
        for lost in 0..TASKS {
            for polls in 0..12 {
                let what = format!("resume: {resumes}, task {lost} lost after {polls} polls");
                let journal = Arc::new(MemoryJournal::new());
                let mut id = None;
                if resumes {
                    // A crash leaves the call unanswered.
                    journal.fail_after(2);
                    let harness = Harness::builder(journal.clone()).build();
                    let crashed = harness.spawn(spawning()).prompt("go").execute().await.unwrap();
                    crashed.join().await.unwrap_err();
                    journal.fail_after(usize::MAX);
                    id = Some(crashed.id());
                }
                let executor = Arc::new(Loses { lost, polls, spawned: AtomicUsize::new(0) });
                let harness = Harness::builder(journal).executor(executor).build();
                let started = match id {
                    Some(id) => returns(&what, harness.resume(id, spawning()).execute()).await,
                    None => returns(&what, harness.spawn(spawning()).prompt("go").execute()).await,
                };
                match started {
                    Ok(handle) => match returns(&what, handle.join()).await {
                        Ok(message) => assert_eq!(message.text(), "done", "{what}"),
                        Err(Error::AgentTaskFailed(_) | Error::Journal(_)) => lost_one += 1,
                        Err(error) => panic!("{what}: {error}"),
                    },
                    Err(Error::AgentTaskFailed(_) | Error::Journal(_)) => lost_one += 1,
                    Err(error) => panic!("{what}: {error}"),
                }
                returns(&what, harness.shutdown()).await;
                assert!(harness.live_agents().is_empty(), "{what}");
            }
        }
        assert!(lost_one > 0);
    }
}

/// The task of the call `a`, which joins its sub-agent. Before it are the pump and the policy.
const CALL: usize = 2;

#[tokio::test]
async fn a_call_whose_task_is_lost_is_answered_once_its_sub_agents_have_ended() {
    let mut children = 0;
    for polls in 0..12 {
        let journal = Arc::new(MemoryJournal::new());
        let executor = Arc::new(Loses { lost: CALL, polls, spawned: AtomicUsize::new(0) });
        let harness = Harness::builder(journal.clone()).executor(executor).build();
        let task = tool("task", |_, cx| {
            async move {
                let lingers = policy(|session| {
                    async move {
                        session.cx().cancel_token().cancelled().await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Err(Error::Cancelled)
                    }
                    .boxed()
                });
                let child = Agent::new(provider([]), lingers);
                cx.spawn(child, Lifetime::Call).execute().await?.join().await?;
                unreachable!("nothing but its call's end stops it")
            }
            .boxed()
        });
        let agent = looping([calls("task", &["a"]), Step::text("done")]).tool(task);
        let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
        assert_eq!(returns("the agent", handle.join()).await.unwrap().text(), "done");
        let mut running = 0;
        for record in journal.records() {
            match &*record.event {
                Event::AgentSpawned(spawned) if spawned.agent != handle.id() => running += 1,
                Event::AgentFinished(finished) if finished.agent != handle.id() => {
                    (running, children) = (running - 1, children + 1);
                }
                Event::MessageAppended(appended) if appended.message.role == Role::Tool => {
                    assert_eq!(running, 0, "answered too early: {polls} polls");
                }
                _ => {}
            }
        }
        check_settled(&harness, &journal).await;
    }
    assert!(children > 0, "the call was never lost with a sub-agent");
}

/// The pump, which makes the agent's writes, is the first task.
#[tokio::test]
async fn an_agent_whose_write_is_lost_ends() {
    for held in 1..4 {
        let gate = Gate::new();
        let journal = FaultyJournal::new(&Arc::new(MemoryJournal::new()), move |append, _| {
            (append == held).then(|| Fault::Hold(gate.clone()))
        });
        let executor = Arc::new(Loses { lost: 0, polls: 50, spawned: AtomicUsize::new(0) });
        let harness = Harness::builder(journal).executor(executor).build();
        let ended = async {
            let agent = looping([calls("ok", &["a"]), Step::text("done")]).tool(ok_tool());
            harness.spawn(agent).prompt("go").execute().await?.join().await
        };
        let ended = returns("the agent", ended).await;
        assert!(matches!(ended, Err(Error::AgentTaskFailed(_))), "write {held}: {ended:?}");
        returns("the shutdown", harness.shutdown()).await;
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Mark;

impl CustomEvent for Mark {
    const KIND: &'static str = "lost_tasks.mark";
}

/// The write of its record is lost after its last `Cx` is gone.
#[tokio::test]
async fn a_test_agent_whose_write_is_lost_ends() {
    let gate = Gate::new();
    let hold = gate.clone();
    let memory = Arc::new(MemoryJournal::new());
    let journal = FaultyJournal::new(&memory, move |_, _| Some(Fault::Hold(hold.clone())));
    let executor = Arc::new(Loses { lost: 0, polls: 500, spawned: AtomicUsize::new(0) });
    let harness = Harness::builder(journal).executor(executor).build();
    let cx = Cx::for_test(&harness);
    let mut record = async move { cx.record(&Mark).await }.boxed();
    assert!(futures::poll!(record.as_mut()).is_pending());
    gate.reached().await;
    drop(record);
    assert_eq!(harness.live_agents().len(), 1, "its write is still being made");
    returns("the shutdown", harness.shutdown()).await;
    assert!(harness.live_agents().is_empty());
}
