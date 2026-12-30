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

use common::calls;
use common::looping;
use common::ok_tool;
use common::tool;
use common::yields;
use futures::FutureExt;
use futures::future::BoxFuture;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Executor;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::TokioExecutor;
use harness_core::ToolValue;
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
