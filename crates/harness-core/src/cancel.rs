//! [`CancelToken`] — reason-bearing wrapper around
//! [`tokio_util::sync::CancellationToken`].
//!
//! `tokio_util`'s token fires a binary "cancelled" signal. Callers that
//! need to distinguish a user-initiated cancellation from an
//! owner-dropped runtime have to thread the source through separately.
//! `CancelToken` carries that source on the token itself so a session
//! reading its own cancel can produce a typed
//! [`crate::Error::Cancelled`] without consulting the runtime.
//!
//! # Design
//!
//! - `own_reason` is per-token. `cancel_with(reason)` is first-wins at
//!   the per-token level; if the token was already cancelled for any
//!   reason, the new call is a no-op for storage but still re-fires
//!   the inner signal (cheap and idempotent).
//! - `root_reason` is shared across the whole tree via
//!   [`std::sync::Arc`]. Every descendant of the runtime's root holds
//!   a clone of the same `Arc<Mutex<Option<CancelReason>>>`, so when
//!   the root is stamped and cancelled, every descendant reads the
//!   stamped reason on its first `reason()` call. This closes the
//!   concurrent-spawn race that a registry-walk design leaves open
//!   (a freshly-spawned agent between the walk and the cancel would
//!   read the default reason).
//!
//! `reason()` precedence: `own_reason` first, then `root_reason`, then
//! [`CancelReason::UserRequested`] as a default. The default is for
//! paths that observe `is_cancelled() == true` but never went through
//! a `cancel_with` (e.g. a `Harness::shutdown` cascade). Callers that
//! need to distinguish "cancelled" from "uncancelled" can use
//! [`CancelToken::was_cancelled`].

use std::sync::Arc;

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::WaitForCancellationFuture;

use crate::error::CancelReason;

pub struct CancelToken {
    inner: CancellationToken,
    own_reason: Mutex<Option<CancelReason>>,
    root_reason: Arc<Mutex<Option<CancelReason>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: CancellationToken::new(),
            own_reason: Mutex::new(None),
            root_reason: Arc::new(Mutex::new(None)),
        }
    }

    pub fn child_token(&self) -> CancelToken {
        CancelToken {
            inner: self.inner.child_token(),
            own_reason: Mutex::new(None),
            root_reason: Arc::clone(&self.root_reason),
        }
    }

    pub fn cancel_with(&self, reason: CancelReason) {
        {
            let mut g = self.own_reason.lock();
            if g.is_none() {
                *g = Some(reason);
            }
        }
        self.inner.cancel();
    }

    pub fn cancel(&self) {
        self.cancel_with(CancelReason::UserRequested);
    }

    /// Stamp the shared `root_reason` so every descendant sees it.
    /// First-wins; the root only records the first stamp so the
    /// cancellation tree is consistent regardless of trigger order.
    /// Call BEFORE `cancel_with` on the root so the stamp is visible
    /// to any concurrent reader.
    pub fn stamp_root_reason(&self, reason: CancelReason) {
        let mut g = self.root_reason.lock();
        if g.is_none() {
            *g = Some(reason);
        }
    }

    pub fn reason(&self) -> CancelReason {
        if let Some(r) = *self.own_reason.lock() {
            return r;
        }
        if let Some(r) = *self.root_reason.lock() {
            return r;
        }
        CancelReason::UserRequested
    }

    /// True when either `own_reason` or `root_reason` has been set.
    /// Diagnostic companion for [`Self::reason`]: lets tests and log
    /// lines distinguish "cancelled for `UserRequested`" from
    /// "uncancelled".
    pub fn was_cancelled(&self) -> bool {
        self.own_reason.lock().is_some() || self.root_reason.lock().is_some()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    pub fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.inner.cancelled()
    }

    pub fn as_inner(&self) -> &CancellationToken {
        &self.inner
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for CancelToken {
    fn clone(&self) -> Self {
        // A `CancelToken` is a logical handle: cloning shares the
        // same `inner` (so `cancel` propagates) and the same
        // `root_reason` Arc (so descendants and the root see each
        // other's stamps). `own_reason` is per-instance, so direct
        // `cancel_with` on the clone does not affect the original's
        // `own_reason` — only the shared `inner` cascade does.
        Self {
            inner: self.inner.clone(),
            own_reason: Mutex::new(None),
            root_reason: Arc::clone(&self.root_reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_defaults_to_user_requested_when_uncancelled() {
        let t = CancelToken::new();
        assert_eq!(t.reason(), CancelReason::UserRequested);
        assert!(!t.was_cancelled());
        assert!(!t.is_cancelled());
    }

    #[test]
    fn cancel_with_records_own_reason() {
        let t = CancelToken::new();
        t.cancel_with(CancelReason::OwnerDropped);
        assert!(t.is_cancelled());
        assert!(t.was_cancelled());
        assert_eq!(t.reason(), CancelReason::OwnerDropped);
    }

    #[test]
    fn cancel_defaults_to_user_requested() {
        let t = CancelToken::new();
        t.cancel();
        assert_eq!(t.reason(), CancelReason::UserRequested);
    }

    #[test]
    fn child_inherits_root_reason_via_arc() {
        let root = CancelToken::new();
        let child = root.child_token();
        let grandchild = child.child_token();
        root.stamp_root_reason(CancelReason::OwnerDropped);
        root.cancel_with(CancelReason::OwnerDropped);
        assert_eq!(child.reason(), CancelReason::OwnerDropped);
        assert_eq!(grandchild.reason(), CancelReason::OwnerDropped);
    }

    #[test]
    fn own_reason_takes_precedence_over_root_reason() {
        let root = CancelToken::new();
        let child = root.child_token();
        root.stamp_root_reason(CancelReason::OwnerDropped);
        child.cancel_with(CancelReason::UserRequested);
        assert_eq!(child.reason(), CancelReason::UserRequested);
        assert_eq!(root.reason(), CancelReason::OwnerDropped);
    }

    #[test]
    fn concurrent_spawn_after_root_cancel_reads_root_reason() {
        // The grandchild is created AFTER the root cancels; its
        // `root_reason` Arc was cloned before the cancel, so the
        // stamp is already visible on the new token.
        let root = CancelToken::new();
        let child = root.child_token();
        root.stamp_root_reason(CancelReason::OwnerDropped);
        root.cancel_with(CancelReason::OwnerDropped);
        let grandchild = child.child_token();
        assert_eq!(grandchild.reason(), CancelReason::OwnerDropped);
    }

    #[test]
    fn first_wins_at_per_token_level() {
        let t = CancelToken::new();
        t.cancel_with(CancelReason::OwnerDropped);
        t.cancel_with(CancelReason::UserRequested);
        assert_eq!(t.reason(), CancelReason::OwnerDropped);
    }

    #[test]
    fn stamp_root_reason_first_wins() {
        let t = CancelToken::new();
        t.stamp_root_reason(CancelReason::OwnerDropped);
        t.stamp_root_reason(CancelReason::UserRequested);
        assert_eq!(t.reason(), CancelReason::OwnerDropped);
    }

    #[test]
    fn clone_shares_inner_and_root_reason() {
        let t = CancelToken::new();
        let c = t.clone();
        t.stamp_root_reason(CancelReason::OwnerDropped);
        t.cancel_with(CancelReason::OwnerDropped);
        assert!(c.is_cancelled());
        assert_eq!(c.reason(), CancelReason::OwnerDropped);
    }
}
