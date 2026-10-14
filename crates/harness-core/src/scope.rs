use std::sync::Arc;

use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::cancel::CancelScope;
use crate::error::CancelCause;

/// Sub-agents that end together: a cancel scope that stops them, and a tracker that waits for
/// them. Scopes nest, and closing one also stops and waits for the agents of the scopes inside
/// it. Cheap to clone; clones share the scope.
#[derive(Clone, Debug)]
pub(crate) struct SpawnScope(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    cancel: CancelScope,
    agents: TaskTracker,
    parent: Option<SpawnScope>,
}

impl SpawnScope {
    /// A scope whose agents' cancel scopes are children of `cancel`.
    pub(crate) fn new(cancel: CancelScope) -> Self {
        Self(Arc::new(Inner { cancel, agents: TaskTracker::new(), parent: None }))
    }

    /// A scope inside this one, which can be closed on its own.
    pub(crate) fn child(&self) -> Self {
        Self(Arc::new(Inner {
            cancel: self.0.cancel.child(),
            agents: TaskTracker::new(),
            parent: Some(self.clone()),
        }))
    }

    /// The scope agents admitted here are cancelled under.
    pub(crate) fn cancel_scope(&self) -> &CancelScope {
        &self.0.cancel
    }

    /// Admit an agent about to be spawned. Holding the tokens until it finishes keeps
    /// [`close`](Self::close) of this scope, and of every scope it is inside, waiting for it.
    /// `None` once this scope is cancelled.
    pub(crate) fn admit(&self) -> Option<Vec<TaskTrackerToken>> {
        let tokens = self.hold();
        // A tracker's tokens and its closed flag share one atomic, so a close of any scope in the
        // chain either waits for this agent's token or is seen here. Checking the cancel too
        // refuses agents as soon as the scope starts closing.
        let closed = std::iter::successors(Some(self), |s| s.0.parent.as_ref())
            .any(|s| s.0.agents.is_closed());
        (!closed && !self.0.cancel.is_cancelled()).then_some(tokens)
    }

    /// Tokens that keep [`close`](Self::close) of this scope, and of every scope it is inside,
    /// waiting until they are dropped.
    pub(crate) fn hold(&self) -> Vec<TaskTrackerToken> {
        let mut tokens = Vec::new();
        let mut scope = Some(self);
        while let Some(s) = scope {
            tokens.push(s.0.agents.token());
            scope = s.0.parent.as_ref();
        }
        tokens
    }

    /// Cancel the scope's agents, refuse new ones, and wait until every admitted agent has
    /// finished.
    pub(crate) async fn close(&self) {
        self.close_for(CancelCause::Cancelled).await;
    }

    /// [`close`](Self::close), cancelling the scope's agents with `cause`.
    pub(crate) async fn close_for(&self, cause: CancelCause) {
        self.0.cancel.cancel_for(cause);
        self.0.agents.close();
        self.0.agents.wait().await;
    }
}

/// A call's [`SpawnScope`], cancelled when dropped, as when the call is aborted.
pub(crate) struct CallScope(SpawnScope);

impl CallScope {
    pub(crate) fn new(scope: SpawnScope) -> Self {
        Self(scope)
    }

    /// Cancel the call's agents and wait for them.
    pub(crate) async fn close(self) {
        self.0.close().await;
    }
}

impl Drop for CallScope {
    fn drop(&mut self) {
        self.0.cancel_scope().cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_inside_one_whose_close_began_admits_nothing() {
        let outer = SpawnScope::new(CancelScope::new());
        let inner = outer.child().child();
        // As when a cancel from above has reached `outer` but not yet `inner`, and a close of
        // `outer` found it already cancelled and closed its tracker.
        outer.0.agents.close();
        assert!(!inner.0.cancel.is_cancelled());
        assert!(inner.admit().is_none());
    }
}
