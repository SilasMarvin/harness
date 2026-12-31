use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::task::Waker;

use crate::driver::Driver;
use crate::driver::Held;
use crate::foreign::contained;
use crate::foreign::discard;
use crate::harness::Running;
use crate::subscription::Emitted;
use crate::watched::Stop;

/// What a change leaves to do once no lock is held.
///
/// First, what it means for other agents. Each is told under its own lock alone, and what that
/// leaves to do is added here, so a change that passes down or up a tree of agents takes neither
/// two of their locks at once nor stack in its depth. Then the code that is not core's: waking
/// tasks, cancelling tokens and dropping users' values. It may call back into any agent, and a
/// panic in it ends nothing else.
#[derive(Default)]
pub(crate) struct After {
    steps: VecDeque<Step>,
    emitted: Vec<Emitted>,
    wakers: Vec<Waker>,
    stops: Vec<Arc<Stop>>,
    wakers_released: Vec<Waker>,
    released: Vec<Box<dyn Any + Send>>,
    running: Vec<Running>,
}

/// What a change means for another agent.
enum Step {
    /// It has been stopped from above.
    Hear(Arc<Driver>),
    /// It is over, and has no pump to end it.
    End(Arc<Driver>),
    /// Something it held has ended.
    Release(Held),
}

impl After {
    pub(crate) fn hear(&mut self, driver: Arc<Driver>) {
        self.steps.push_back(Step::Hear(driver));
    }

    pub(crate) fn end(&mut self, driver: Arc<Driver>) {
        self.steps.push_back(Step::End(driver));
    }

    pub(crate) fn release_held(&mut self, held: Option<Held>) {
        self.steps.extend(held.map(Step::Release));
    }

    pub(crate) fn emitted(&mut self, emitted: Emitted) {
        self.emitted.push(emitted);
    }

    pub(crate) fn wake(&mut self, wakers: impl IntoIterator<Item = Waker>) {
        self.wakers.extend(wakers);
    }

    pub(crate) fn cancel_tokens(&mut self, stop: Arc<Stop>) {
        self.stops.push(stop);
    }

    /// Drop `waker` without waking it.
    pub(crate) fn release_waker(&mut self, waker: Option<Waker>) {
        self.wakers_released.extend(waker);
    }

    pub(crate) fn release(&mut self, value: impl Any + Send) {
        self.released.push(Box::new(value));
    }

    /// Drop `running` once all else is done.
    pub(crate) fn release_running(&mut self, running: Option<Running>) {
        self.running.extend(running);
    }

    pub(crate) fn run(mut self) {
        while let Some(step) = self.steps.pop_front() {
            match step {
                Step::Hear(driver) => {
                    driver.hear(&mut self);
                    self.release(driver);
                }
                Step::End(driver) => {
                    driver.end_with(&mut self);
                    self.release(driver);
                }
                Step::Release(held) => held.release(&mut self),
            }
        }
        for stop in self.stops {
            stop.cancel_tokens();
        }
        for emitted in self.emitted {
            emitted.wake();
        }
        for waker in self.wakers {
            let _ = contained(|| waker.wake());
        }
        self.wakers_released.into_iter().for_each(discard);
        self.released.into_iter().for_each(discard);
    }
}
