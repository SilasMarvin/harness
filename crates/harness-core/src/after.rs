use std::any::Any;
use std::sync::Arc;
use std::task::Waker;

use tokio_util::sync::CancellationToken;

use crate::driver::Driver;
use crate::subscription::Emitted;

/// What a change to an agent leaves to do once its lock, and those of the agents above it, are
/// free: waking a task, cancelling a token and dropping a value can each run code that calls back
/// into the agent.
#[derive(Default)]
pub(crate) struct After {
    tokens: Vec<CancellationToken>,
    emitted: Vec<Emitted>,
    wakers: Vec<Waker>,
    released: Vec<Box<dyn Any + Send>>,
    over: Vec<Arc<Driver>>,
}

impl After {
    pub(crate) fn cancel(&mut self, token: CancellationToken) {
        self.tokens.push(token);
    }

    pub(crate) fn emitted(&mut self, emitted: Emitted) {
        self.emitted.push(emitted);
    }

    pub(crate) fn wake(&mut self, waker: Option<Waker>) {
        self.wakers.extend(waker);
    }

    pub(crate) fn release(&mut self, value: impl Any + Send) {
        self.released.push(Box::new(value));
    }

    /// End `driver`'s registration: it is over and has no pump to do it.
    pub(crate) fn end(&mut self, driver: Arc<Driver>) {
        self.over.push(driver);
    }

    pub(crate) fn run(self) {
        for token in self.tokens {
            token.cancel();
        }
        for emitted in self.emitted {
            emitted.wake();
        }
        for waker in self.wakers {
            waker.wake();
        }
        for driver in self.over {
            driver.end();
        }
        drop(self.released);
    }
}
