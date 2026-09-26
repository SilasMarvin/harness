use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

/// Why an agent was cancelled. Read it with [`Cx::cancel_cause`](crate::Cx::cancel_cause).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelCause {
    /// The agent, one of its ancestors, or a [`CancelScope`] it was spawned under was cancelled.
    Cancelled,
    /// The runtime shut down. The agent finishes with [`Error::ShutDown`](crate::Error::ShutDown)
    /// rather than [`Error::Cancelled`](crate::Error::Cancelled).
    ShutDown,
}

/// A cancel token that records that it was cancelled on purpose. Agents spawned
/// [`under`](crate::SpawnBuilder::under) a scope are cancelled with it, and report
/// [`CancelCause::Cancelled`] rather than [`CancelCause::ShutDown`] when it was the scope that
/// cancelled them. Cheap to clone; clones share the scope.
#[derive(Clone, Debug)]
pub struct CancelScope {
    pub(crate) token: CancellationToken,
    node: Arc<Node>,
}

/// One link in a chain of scopes, from an agent's own scope to the scopes it descends from.
#[derive(Debug)]
struct Node {
    /// Set, before the token is cancelled, by a deliberate cancel.
    cancelled: AtomicBool,
    parent: Option<Arc<Node>>,
}

impl CancelScope {
    /// A scope that nothing else cancels.
    pub fn new() -> Self {
        let node = Arc::new(Node { cancelled: AtomicBool::new(false), parent: None });
        Self { token: CancellationToken::new(), node }
    }

    /// Cancel the scope and every agent under it. Does nothing to the recorded cause if the scope
    /// was already cancelled, for example by a shutdown.
    pub fn cancel(&self) {
        if !self.token.is_cancelled() {
            self.node.cancelled.store(true, Ordering::SeqCst);
            self.token.cancel();
        }
    }

    /// The scope's token. Cancelling it directly records no cause: agents under the scope then
    /// count as cancelled only if the runtime is not shutting down when their cause is first
    /// read, and as shut down otherwise. Use [`cancel`](Self::cancel) instead.
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// Whether the scope's token is cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// A scope cancelled with this one, and on its own without affecting this one.
    pub(crate) fn child(&self) -> Self {
        let node =
            Arc::new(Node { cancelled: AtomicBool::new(false), parent: Some(self.node.clone()) });
        Self { token: self.token.child_token(), node }
    }

    /// Whether this scope or one it descends from was cancelled with [`cancel`](Self::cancel).
    pub(crate) fn cancelled_on_purpose(&self) -> bool {
        let mut node = Some(&self.node);
        while let Some(n) = node {
            if n.cancelled.load(Ordering::SeqCst) {
                return true;
            }
            node = n.parent.as_ref();
        }
        false
    }
}

impl Default for CancelScope {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_sees_its_ancestors_cancel_but_not_the_reverse() {
        let root = CancelScope::new();
        let child = root.child();
        let grandchild = child.child();
        grandchild.cancel();
        assert!(!child.is_cancelled() && !child.cancelled_on_purpose());

        child.cancel();
        let other = child.child();
        assert!(other.is_cancelled() && other.cancelled_on_purpose());
        assert!(!root.cancelled_on_purpose());
    }

    #[test]
    fn cancelling_the_token_directly_records_nothing() {
        let scope = CancelScope::new();
        scope.token().cancel();
        scope.cancel();
        assert!(scope.is_cancelled() && !scope.cancelled_on_purpose());
    }
}
