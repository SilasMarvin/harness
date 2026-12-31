use std::sync::Arc;
use std::sync::Weak;

use harness_kernel::Cause;
use parking_lot::Mutex;

/// What has stopped the scope an agent was spawned under.
///
/// The scope records it here while its own agent is locked, and the agent reads it before its
/// kernel takes any input. So a stop reaches a whole tree at the moment it reaches the top of it,
/// though each agent below hears of it under its own lock and later: no other cause can come first
/// in between.
#[derive(Default)]
pub(super) struct Told(Mutex<From>);

#[derive(Clone, Default)]
struct From {
    cause: Option<Cause>,
    /// It was stopped by force.
    forced: bool,
    /// What the agent that has the scope was told. `None` under the runtime.
    above: Option<Weak<Told>>,
}

impl Told {
    /// The agent goes under a scope of the agent that `above` belongs to.
    pub(super) fn under(&self, above: &Arc<Told>) {
        *self.0.lock() = From { above: Some(Arc::downgrade(above)), ..From::default() };
    }

    /// The agent was not started there after all.
    pub(super) fn forget(&self) {
        *self.0.lock() = From::default();
    }

    /// The scope was stopped for `cause`, now by force if `force`.
    pub(super) fn tell(&self, cause: Cause, force: bool) {
        let mut from = self.0.lock();
        from.cause.get_or_insert(cause);
        from.forced |= force;
    }

    pub(super) fn is_forced(&self) -> bool {
        self.0.lock().forced
    }

    pub(super) fn cause(&self) -> Option<Cause> {
        self.0.lock().cause
    }

    /// What stops the agent now that the runtime shuts down: the shutdown, unless one of those
    /// above it was told of another cause before, which it has not passed on yet. The agent is told
    /// of it, so that all below it find the same however late another cause is passed on.
    pub(super) fn cause_in_shutdown(self: &Arc<Self>) -> Cause {
        let mut below = Vec::new();
        let mut at = self.clone();
        let found = loop {
            let from = at.0.lock().clone();
            if from.cause.is_some() {
                break from.cause;
            }
            below.push(at);
            match from.above.and_then(|above| above.upgrade()) {
                Some(above) => at = above,
                None => break None,
            }
        };
        // Those below may have been told since they were read, by one that had heard the shutdown
        // before `found` reached it.
        let cause = below.iter().find_map(|told| told.cause()).or(found);
        *self.0.lock().cause.get_or_insert(cause.unwrap_or(Cause::ShutDown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three generations, the oldest first.
    fn line() -> [Arc<Told>; 3] {
        let line: [Arc<Told>; 3] = std::array::from_fn(|_| Arc::default());
        line[1].under(&line[0]);
        line[2].under(&line[1]);
        line
    }

    #[test]
    fn a_shutdown_stops_what_was_told_of_nothing() {
        assert!(line().iter().all(|told| told.cause_in_shutdown() == Cause::ShutDown));
    }

    #[test]
    fn a_cause_on_its_way_down_comes_before_the_shutdown() {
        let line = line();
        line[1].tell(Cause::ParentFinished, false);
        assert_eq!(line[2].cause(), None);
        let causes = line.each_ref().map(|told| told.cause_in_shutdown());
        assert_eq!(causes, [Cause::ShutDown, Cause::ParentFinished, Cause::ParentFinished]);
    }

    #[test]
    fn the_nearest_cause_counts_and_the_first_told() {
        let line = line();
        line[2].tell(Cause::ShutDown, false);
        line[0].tell(Cause::Cancelled, false);
        line[2].tell(Cause::Cancelled, false);
        assert_eq!(line[2].cause(), Some(Cause::ShutDown));
        assert_eq!(line[2].cause_in_shutdown(), Cause::ShutDown);
        assert_eq!(line[1].cause_in_shutdown(), Cause::Cancelled);
    }

    /// The oldest was cancelled before it could hear of the shutdown, and passes that on only once
    /// the one below it has found the shutdown.
    #[test]
    fn a_shutdown_that_stops_an_agent_stops_all_below_it() {
        let line = line();
        assert_eq!(line[1].cause_in_shutdown(), Cause::ShutDown);
        line[1].tell(Cause::Cancelled, false);
        assert_eq!(line[1].cause(), Some(Cause::ShutDown));
        assert_eq!(line[2].cause_in_shutdown(), Cause::ShutDown);
    }

    #[test]
    fn a_launch_that_failed_leaves_nothing_told() {
        let [above, told, _] = line();
        above.tell(Cause::Cancelled, false);
        told.tell(Cause::Cancelled, false);
        told.forget();
        assert_eq!((told.cause(), told.cause_in_shutdown()), (None, Cause::ShutDown));
    }
}
