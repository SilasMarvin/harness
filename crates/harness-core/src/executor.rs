use std::future::Future;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::oneshot;

/// What runs a [`Harness`](crate::Harness)'s tasks and times its waits:
/// [`TokioExecutor`] unless [`HarnessBuilder::executor`](crate::HarnessBuilder::executor) chose
/// another. Every task the runtime starts and every timer it sets goes through it, so a test can
/// run agents on a scheduler and a clock of its own.
pub trait Executor: Send + Sync {
    /// Run `task` to completion, whatever becomes of the caller. A panic in it ends only that
    /// task.
    fn spawn(&self, task: BoxFuture<'static, ()>);

    /// A future that completes once `duration` has passed since this call. [`Duration::MAX`] is a
    /// wait that never ends.
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()>;
}

/// Runs tasks on the Tokio runtime of the calling thread, and timers on its clock. Both of its
/// methods panic on a thread that is in no Tokio runtime, so poll the futures of a harness that
/// uses it in one: spawning, resuming, abandoning, requesting and
/// [`Cx::record`](crate::Cx::record) start a task or a timer where they are polled, and
/// [`Cx::sleep`](crate::Cx::sleep) where it is called.
///
/// Of these, `Cx::sleep`, [`Cx::request`](crate::Cx::request) and
/// [`Endpoint::request`](crate::Endpoint::request) set a timer, whatever the duration, and also
/// panic in a runtime built without its time driver
/// ([`enable_time`](tokio::runtime::Builder::enable_time)).
pub struct TokioExecutor;

impl Executor for TokioExecutor {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        tokio::spawn(task);
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Runs `task` on `executor`. The receiver yields its output, and fails if the task panicked or
/// its executor stopped. Dropping the receiver leaves the task running.
pub(crate) fn spawn<T: Send + 'static>(
    executor: &dyn Executor,
    task: impl Future<Output = T> + Send + 'static,
) -> oneshot::Receiver<T> {
    let (tx, rx) = oneshot::channel();
    executor.spawn(Box::pin(async move {
        // The task and all it holds are gone before its output is visible.
        let output = task.await;
        let _ = tx.send(output);
    }));
    rx
}
