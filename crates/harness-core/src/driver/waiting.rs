use std::future::Future;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use harness_kernel::Outcome as Done;
use harness_kernel::Ticket;
use tokio_util::sync::CancellationToken;

use super::Driver;
use super::ScopeId;
use crate::error::Error;
use crate::error::Result;

/// What a request asks of the agent, which says how its errors read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    Start,
    Push,
    Checkpoint,
    Context,
    Call,
    Sample,
    Dispatch,
    Record,
    Park,
    Receive,
    Interrupt,
}

/// A request that has not returned.
pub(super) struct Waiter {
    pub(super) asked: Asked,
    /// The scope and token of the middleware chain it is to run.
    pub(super) run: Option<(ScopeId, CancellationToken)>,
    pub(super) reply: Option<Result<Done>>,
    pub(super) waker: Option<Waker>,
}

impl Waiter {
    pub(super) fn new(asked: Asked) -> Self {
        Self { asked, run: None, reply: None, waker: None }
    }
}

/// A request of the kernel, whose output is its answer. Dropping it before it has returned that
/// drops the request, as [`Input::Drop`](harness_kernel::Input::Drop) says.
pub(crate) struct Waiting {
    driver: Arc<Driver>,
    op: Ticket,
    done: bool,
}

impl Waiting {
    pub(super) fn new(driver: Arc<Driver>, op: Ticket) -> Self {
        Self { driver, op, done: false }
    }

    pub(crate) fn op(&self) -> Ticket {
        self.op
    }

    /// Wait until the request's middleware chain is to run, in the scope and until the token
    /// returned. Fails if the request does first.
    pub(crate) async fn run(&mut self) -> Result<(ScopeId, CancellationToken)> {
        poll_fn(|cx| {
            self.poll_waiter(cx, |waiter| match waiter.reply.take() {
                Some(reply) => Some(Err(reply.err().unwrap_or(Error::Closed))),
                None => waiter.run.take().map(Ok),
            })
        })
        .await
        .inspect_err(|_| self.done = true)
    }

    fn poll_waiter<T>(
        &self,
        cx: &mut Context<'_>,
        take: impl FnOnce(&mut Waiter) -> Option<T>,
    ) -> Poll<T> {
        self.driver.with(|inner, after| {
            let waiter = inner.waiting.get_mut(&self.op).expect("it waits until it is done");
            match take(waiter) {
                Some(taken) => Poll::Ready(taken),
                None => {
                    after.release(waiter.waker.replace(cx.waker().clone()));
                    Poll::Pending
                }
            }
        })
    }
}

impl Future for Waiting {
    type Output = Result<Done>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let polled = self.poll_waiter(cx, |waiter| waiter.reply.take());
        self.done = polled.is_ready();
        polled
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.driver.with(|inner, after| {
            let waiter = inner.waiting.remove(&self.op).expect("it waits until it is dropped");
            after.release(waiter.waker);
            if let Some((scope, _)) = waiter.run {
                inner.scopes.leave(scope, after);
            }
            if !self.done {
                inner.dropped(self.op, after);
            }
        });
    }
}
