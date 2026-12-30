//! State that futures wait on, and the signals built on it. The wakers of those futures belong to
//! whoever polls them, so waking them is left to an [`After`], one at a time.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::future::Future;
use std::future::poll_fn;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::after::After;
use crate::foreign::contained;
use crate::foreign::discard;

/// A value under a lock, and the futures waiting for it to change.
#[derive(Default)]
pub(crate) struct Watched<S>(Mutex<Inner<S>>);

#[derive(Default)]
struct Inner<S> {
    value: S,
    waiting: BTreeMap<u64, Waker>,
    /// Names the next future to wait.
    next: u64,
}

impl<S> Watched<S> {
    pub(crate) fn new(value: S) -> Self {
        Self(Mutex::new(Inner { value, waiting: BTreeMap::new(), next: 0 }))
    }

    /// Use the value without telling those who wait.
    pub(crate) fn with<T>(&self, use_it: impl FnOnce(&mut S) -> T) -> T {
        use_it(&mut self.0.lock().value)
    }

    /// Change the value, and leave it to `after` to wake those who wait.
    pub(crate) fn change<T>(&self, after: &mut After, change: impl FnOnce(&mut S) -> T) -> T {
        let mut inner = self.0.lock();
        let changed = change(&mut inner.value);
        after.wake(std::mem::take(&mut inner.waiting).into_values());
        changed
    }

    /// Wait until `ready` finds what it looks for.
    pub(crate) fn until<T>(
        &self,
        mut ready: impl FnMut(&mut S) -> Option<T>,
    ) -> impl Future<Output = T> {
        let mut wait = Wait { watched: self, key: None };
        poll_fn(move |cx| wait.poll(cx, &mut ready))
    }
}

/// A future waiting for a [`Watched`] to change.
struct Wait<'a, S> {
    watched: &'a Watched<S>,
    /// Names its waker.
    key: Option<u64>,
}

impl<S> Wait<'_, S> {
    fn poll<T>(
        &mut self,
        cx: &mut Context<'_>,
        ready: &mut impl FnMut(&mut S) -> Option<T>,
    ) -> Poll<T> {
        {
            let mut inner = self.watched.0.lock();
            if let Some(found) = ready(&mut inner.value) {
                return Poll::Ready(found);
            }
            let waker = self.key.and_then(|key| inner.waiting.get(&key));
            if waker.is_some_and(|waker| waker.will_wake(cx.waker())) {
                return Poll::Pending;
            }
        }
        // Cloning and dropping a waker runs its owner's code, so neither is done under the lock.
        let waker = cx.waker().clone();
        let mut inner = self.watched.0.lock();
        if let Some(found) = ready(&mut inner.value) {
            drop(inner);
            discard(waker);
            return Poll::Ready(found);
        }
        let key = *self.key.get_or_insert(inner.next);
        inner.next = inner.next.max(key + 1);
        let replaced = inner.waiting.insert(key, waker);
        drop(inner);
        discard(replaced);
        Poll::Pending
    }
}

impl<S> Drop for Wait<'_, S> {
    fn drop(&mut self) {
        let Some(key) = self.key else { return };
        let waker = self.watched.0.lock().waiting.remove(&key);
        discard(waker);
    }
}

/// Something that happens once.
#[derive(Default)]
pub(crate) struct Signal(Watched<bool>);

impl Signal {
    pub(crate) fn fire(&self, after: &mut After) {
        self.0.change(after, |fired| *fired = true);
    }

    pub(crate) fn is_fired(&self) -> bool {
        self.0.with(|fired| *fired)
    }

    pub(crate) fn wait(&self) -> impl Future<Output = ()> {
        self.0.until(|fired| fired.then_some(()))
    }
}

thread_local! {
    /// This thread is cancelling tokens.
    static CANCELS: Cell<bool> = const { Cell::new(false) };
}

/// Tells an agent, or one call of it, to stop.
///
/// Core waits on `signal`, never on a token it gives out. A [`CancellationToken`] wakes whoever
/// waits on its children while it holds its own lock (`cancel` in tokio-util 0.7.18), so a waker
/// that drops another of its children there deadlocks, and one that panics poisons that lock: the
/// children not told yet are never cancelled, and any further use of the token panics. Tokens with
/// no parent in common would not share a lock, but nothing tells when the last handle of one is
/// dropped, so a list of them would grow for as long as the call runs.
#[derive(Default)]
pub(crate) struct Stop {
    signal: Signal,
    /// The parent of the tokens given out.
    tokens: OnceLock<CancellationToken>,
    /// Someone cancels `tokens`, or has.
    cancelling: AtomicBool,
    /// A waker panicked as `tokens` was cancelled.
    poisoned: AtomicBool,
}

impl Stop {
    pub(crate) fn signal(&self) -> &Signal {
        &self.signal
    }

    pub(crate) fn fire(self: &Arc<Self>, after: &mut After) {
        self.signal.fire(after);
        if self.tokens.get().is_some() {
            after.cancel_tokens(self.clone());
        }
    }

    /// Cancel the tokens given out, or wait until whoever is at it has.
    ///
    /// A waker that one of them wakes may do this in turn, with the lock of its tokens held. It
    /// waits for no other: that may be the same lock, or that of someone who waits for this one.
    pub(crate) fn cancel_tokens(&self) {
        let Some(tokens) = self.tokens.get() else { return };
        let in_waker = CANCELS.get();
        let begun = self.cancelling.swap(true, Ordering::SeqCst);
        if begun && in_waker || self.poisoned.load(Ordering::SeqCst) {
            return;
        }
        CANCELS.set(true);
        if contained(|| tokens.cancel()).is_err() {
            self.poisoned.store(true, Ordering::SeqCst);
        }
        CANCELS.set(in_waker);
    }

    /// A new token, cancelled by the stop.
    pub(crate) fn token(&self) -> CancellationToken {
        let stopped = || {
            let token = CancellationToken::new();
            token.cancel();
            token
        };
        if self.signal.is_fired() {
            return stopped();
        }
        let tokens = self.tokens.get_or_init(CancellationToken::new);
        let token = contained(|| tokens.child_token()).unwrap_or_else(|_| stopped());
        // Whoever fired it may have found no tokens to cancel.
        if self.signal.is_fired() {
            token.cancel();
        }
        token
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        if *self.poisoned.get_mut() {
            // Dropping the token would panic.
            std::mem::forget(self.tokens.take());
        }
    }
}
