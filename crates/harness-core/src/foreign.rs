//! Running code that is not core's: a waker, a future a user gave, the drop of a user's value.
//!
//! None of it runs with a lock of core's held, since it may call back into core, and a panic in it
//! ends nothing else. The panic hook has reported the panic by the time it is contained.

use std::any::Any;
use std::future::Future;
use std::future::poll_fn;
use std::ops::Deref;
use std::ops::DerefMut;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::task::Poll;

use crate::error::Error;
use crate::watched::Signal;

/// Do `work`. Fails with the message of its panic.
pub(crate) fn contained<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(work)).map_err(|panic| {
        let message = panic_message(&panic);
        if let Err(again) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
            // Its drop may panic too, and so on.
            std::mem::forget(again);
        }
        message
    })
}

/// Drop `value`.
pub(crate) fn discard<T>(value: T) {
    let _ = contained(|| drop(value));
}

/// The text of `error`, which may be one of a user's own type.
pub(crate) fn text(error: &Error) -> String {
    contained(|| error.to_string())
        .unwrap_or_else(|panic| format!("an error whose message panicked: {panic}"))
}

/// Run the future that `call` returns to its end. Fails with the message of its panic, or of that
/// of `call`. A future that returned and panics as it is dropped has returned.
pub(crate) async fn run<F: Future>(call: impl FnOnce() -> F) -> Result<F::Output, String> {
    let mut work = Guarded::new(Box::pin(contained(call)?));
    poll_fn(|cx| match contained(|| work.as_mut().poll(cx)) {
        Ok(Poll::Pending) => Poll::Pending,
        Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
        Err(panic) => Poll::Ready(Err(panic)),
    })
    .await
}

/// [`run`] until `stop`, and drop what runs. `None` if it was stopped.
pub(crate) async fn run_until<F: Future>(
    stop: &Signal,
    call: impl FnOnce() -> F,
) -> Option<Result<F::Output, String>> {
    tokio::select! {
        biased;
        () = stop.wait() => None,
        ran = run(call) => Some(ran),
    }
}

/// A user's value, whose drop is contained. Core keeps every one it holds in one of these: a
/// second panic while the first unwinds, as from two values of one collection or struct, would end
/// the process.
#[derive(Clone)]
pub(crate) struct Guarded<T>(Option<T>);

/// A user's shared value.
pub(crate) type Shared<T> = Guarded<Arc<T>>;

impl<T> Guarded<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Some(value))
    }

    pub(crate) fn into_inner(mut self) -> T {
        self.0.take().expect("only its drop takes it")
    }
}

impl<T> Deref for Guarded<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("only its drop takes it")
    }
}

impl<T> DerefMut for Guarded<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().expect("only its drop takes it")
    }
}

impl<T> Drop for Guarded<T> {
    fn drop(&mut self) {
        discard(self.0.take());
    }
}

fn panic_message(panic: &Box<dyn Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "a panic with no message".to_string()
    }
}
