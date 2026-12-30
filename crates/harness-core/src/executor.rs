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

    /// Whether [`spawn`](Self::spawn) can be called here. A dropped
    /// [`Harness`](crate::Harness) starts no cleanup task where it cannot.
    fn can_spawn(&self) -> bool {
        true
    }
}

/// Runs tasks on the Tokio runtime of the calling thread, and timers on its clock.
pub struct TokioExecutor;

impl Executor for TokioExecutor {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        tokio::spawn(task);
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }

    fn can_spawn(&self) -> bool {
        tokio::runtime::Handle::try_current().is_ok()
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
