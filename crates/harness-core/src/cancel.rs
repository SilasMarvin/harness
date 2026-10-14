use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use tokio_util::sync::CancellationToken;

use crate::error::CancelCause;

/// A cancel token that records why it was cancelled on purpose, so an agent can tell a cancel of
/// itself or an ancestor ([`CancelCause::Cancelled`]) or its parent finishing
/// ([`CancelCause::ParentFinished`]) from a shutdown, which cancels the runtime's root scope's
/// token without recording a cause ([`CancelCause::ShutDown`]). Cheap to clone; clones share the
/// scope.
#[derive(Clone, Debug)]
pub(crate) struct CancelScope {
    pub(crate) token: CancellationToken,
    node: Arc<Node>,
}

/// One link in a chain of scopes, from an agent's own scope to the scopes it descends from.
#[derive(Debug)]
struct Node {
    /// The cause of a deliberate cancel, stored before the token is cancelled; [`NONE`] if none.
    cause: AtomicU8,
    parent: Option<Arc<Node>>,
}

const NONE: u8 = 0;

fn encode(cause: CancelCause) -> u8 {
    match cause {
        CancelCause::Cancelled => 1,
        CancelCause::ParentFinished => 2,
        CancelCause::ShutDown => 3,
    }
}

fn decode(cause: u8) -> Option<CancelCause> {
    match cause {
        1 => Some(CancelCause::Cancelled),
        2 => Some(CancelCause::ParentFinished),
        3 => Some(CancelCause::ShutDown),
        _ => None,
    }
}

impl CancelScope {
    /// A scope that nothing else cancels.
    pub(crate) fn new() -> Self {
        let node = Arc::new(Node { cause: AtomicU8::new(NONE), parent: None });
        Self { token: CancellationToken::new(), node }
    }

    /// Cancel the scope and every agent under it, as [`CancelCause::Cancelled`].
    pub(crate) fn cancel(&self) {
        self.cancel_for(CancelCause::Cancelled);
    }

    /// Cancel the scope and every agent under it, recording `cause`. Does nothing to the recorded
    /// cause if the scope was already cancelled, for example by a shutdown.
    pub(crate) fn cancel_for(&self, cause: CancelCause) {
        if !self.token.is_cancelled() {
            self.node.cause.store(encode(cause), Ordering::SeqCst);
            self.token.cancel();
        }
    }

    /// The scope's token. Cancelling it directly records no cause: agents under the scope then
    /// count as cancelled only if the runtime is not shutting down when their cause is first
    /// read, and as shut down otherwise. Use [`cancel`](Self::cancel) instead.
    pub(crate) fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// Whether the scope's token is cancelled.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// A scope cancelled with this one, and on its own without affecting this one.
    pub(crate) fn child(&self) -> Self {
        let node = Arc::new(Node { cause: AtomicU8::new(NONE), parent: Some(self.node.clone()) });
        Self { token: self.token.child_token(), node }
    }

    /// The cause recorded by the nearest of this scope and the scopes it descends from that was
    /// cancelled with [`cancel_for`](Self::cancel_for), which is the one whose cancel reached
    /// this scope first. `None` if none was.
    pub(crate) fn cause(&self) -> Option<CancelCause> {
        let mut node = Some(&self.node);
        while let Some(n) = node {
            if let Some(cause) = decode(n.cause.load(Ordering::SeqCst)) {
                return Some(cause);
            }
            node = n.parent.as_ref();
        }
        None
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
        assert!(!child.is_cancelled() && child.cause().is_none());

        child.cancel();
        let other = child.child();
        assert!(other.is_cancelled() && other.cause() == Some(CancelCause::Cancelled));
        assert!(root.cause().is_none());
    }

    #[test]
    fn the_nearest_cancel_is_the_cause() {
        let root = CancelScope::new();
        let child = root.child();
        let grandchild = child.child();
        child.cancel_for(CancelCause::ParentFinished);
        root.cancel();
        assert_eq!(grandchild.cause(), Some(CancelCause::ParentFinished));
        child.cancel();
        assert_eq!(
            child.cause(),
            Some(CancelCause::ParentFinished),
            "a later cancel records nothing"
        );
    }

    #[test]
    fn cancelling_the_token_directly_records_nothing() {
        let scope = CancelScope::new();
        scope.token().cancel();
        scope.cancel();
        assert!(scope.is_cancelled() && scope.cause().is_none());
    }
}
