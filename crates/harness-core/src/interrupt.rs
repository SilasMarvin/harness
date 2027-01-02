use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use futures::FutureExt;
use futures::future::BoxFuture;

use crate::after::After;
use crate::error::Error;
use crate::error::Result;
use crate::foreign::Guarded;
use crate::watched::Watched;

/// What became of the work that an [interrupt](crate::AgentHandle::interrupt) was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Interrupt {
    /// It has stopped, and the journal says so for good: its
    /// [`AgentInterrupted`](crate::event::AgentInterrupted) is durable, after the results of its
    /// tool uses, each of which has one, parked calls included. A resumed agent runs none of its
    /// calls again, and [`Session::is_interrupted`](crate::Session::is_interrupted) tells its
    /// policy of the interrupt until something is appended to the history.
    Stopped,
    /// It had ended, by itself or by an earlier interrupt, and nothing of this one is journaled,
    /// nor is its note: the agent was waiting for input, or came to wait for it or returned its
    /// message before anything reported the interrupt, or had gone on to other work than that for
    /// the delivery the interrupt was for.
    AlreadyOver,
}

/// An interrupt that has been made, and whose output says what became of the work. Dropping it
/// takes nothing back. See [`AgentHandle::interrupt`](crate::AgentHandle::interrupt).
pub struct Interrupting(BoxFuture<'static, Result<Interrupt>>);

impl Interrupting {
    pub(crate) fn new(answer: Arc<Answer>) -> Self {
        Self(Box::pin(async move { answer.wait().await }))
    }

    /// One that was refused.
    pub(crate) fn refused(error: Error) -> Self {
        Self(Box::pin(std::future::ready(Err(error))))
    }
}

impl Future for Interrupting {
    type Output = Result<Interrupt>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.poll_unpin(cx)
    }
}

impl fmt::Debug for Interrupting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interrupting").finish_non_exhaustive()
    }
}

/// What whoever made an interrupt is told.
#[derive(Default)]
pub(crate) struct Answer(Watched<Option<Guarded<Result<Interrupt>>>>);

impl Answer {
    pub(crate) fn given(answer: Result<Interrupt>) -> Arc<Self> {
        Arc::new(Self(Watched::new(Some(Guarded::new(answer)))))
    }

    pub(crate) fn give(&self, answer: Result<Interrupt>, after: &mut After) {
        self.0.change(after, |given| *given = Some(Guarded::new(answer)));
    }

    async fn wait(&self) -> Result<Interrupt> {
        self.0.until(|given| given.as_deref().cloned()).await
    }
}
