use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use futures::StreamExt;
use futures::future::AbortHandle;
use futures::future::Abortable;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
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

/// Tasks whose outputs are taken as they finish. Dropping it aborts those still running.
pub(crate) struct TaskSet<T> {
    executor: Arc<dyn Executor>,
    running: FuturesUnordered<Running<T>>,
}

struct Running<T> {
    index: usize,
    output: oneshot::Receiver<Option<T>>,
    abort: AbortHandle,
}

impl<T: Send + 'static> TaskSet<T> {
    pub(crate) fn new(executor: Arc<dyn Executor>) -> Self {
        Self { executor, running: FuturesUnordered::new() }
    }

    /// Start `task`, which `index` tells from the others.
    pub(crate) fn spawn(&self, index: usize, task: impl Future<Output = T> + Send + 'static) {
        let (abort, registration) = AbortHandle::new_pair();
        let task = Abortable::new(task, registration);
        let output = spawn(&*self.executor, async move { task.await.ok() });
        self.running.push(Running { index, output, abort });
    }

    pub(crate) fn len(&self) -> usize {
        self.running.len()
    }

    /// The next task to finish, and its output, `None` if it panicked or its executor stopped.
    /// `None` when no task is left. Cancel-safe.
    pub(crate) async fn join_next(&mut self) -> Option<(usize, Option<T>)> {
        self.running.next().await
    }
}

impl<T> Future for Running<T> {
    type Output = (usize, Option<T>);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let index = self.index;
        Pin::new(&mut self.output).poll(cx).map(|output| (index, output.ok().flatten()))
    }
}

impl<T> Drop for Running<T> {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_set_yields_each_task_by_index_and_a_panicked_one_without_output() {
        let mut set = TaskSet::new(Arc::new(TokioExecutor));
        set.spawn(0, async { "a" });
        set.spawn(1, async { panic!("task panic") });
        assert_eq!(set.len(), 2);
        let mut joined = vec![set.join_next().await.unwrap(), set.join_next().await.unwrap()];
        joined.sort();
        assert_eq!(joined, [(0, Some("a")), (1, None)]);
        assert_eq!(set.join_next().await, None);
    }

    #[tokio::test]
    async fn dropping_a_set_drops_its_tasks() {
        let (held, dropped) = oneshot::channel::<()>();
        let set = TaskSet::new(Arc::new(TokioExecutor));
        set.spawn(0, async move {
            let _held = held;
            std::future::pending::<()>().await
        });
        tokio::task::yield_now().await;
        drop(set);
        assert!(dropped.await.is_err(), "the task's future was dropped");
    }
}
