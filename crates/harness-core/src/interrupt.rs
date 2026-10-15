use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::content::Content;

/// An agent's units of interruptible work, one at a time; see
/// [`AgentHandle::interrupt`](crate::AgentHandle::interrupt). Each has a token, a child of the
/// agent's, that the session's calls for it run under.
pub(crate) struct Interrupts {
    agent: CancellationToken,
    current: Mutex<Current>,
    /// The notes of interrupts a session call has reported and the session has not journaled, in
    /// the order they were reported; `None` for an interrupt without one.
    reported: Mutex<Vec<Option<Content>>>,
}

struct Current {
    work: Work,
    /// The note of the interrupt that stopped `work`, if it has one.
    note: Option<Content>,
}

/// One unit of work: its token, and a number that tells it from the units before and after it.
#[derive(Clone)]
pub(crate) struct Work {
    number: u64,
    pub(crate) token: CancellationToken,
}

impl Interrupts {
    /// Units of work under `agent`, starting with the first.
    pub(crate) fn new(agent: CancellationToken) -> Self {
        let work = Work { number: 0, token: agent.child_token() };
        Self {
            agent,
            current: Mutex::new(Current { work, note: None }),
            reported: Mutex::default(),
        }
    }

    pub(crate) fn current(&self) -> Work {
        self.current.lock().work.clone()
    }

    /// Interrupt the current unit of work with `note`, an empty one counting as none. Does
    /// nothing if it is already interrupted, so the first note stays.
    pub(crate) fn interrupt(&self, note: Option<Content>) {
        let mut current = self.current.lock();
        if current.work.token.is_cancelled() {
            return;
        }
        current.note = note.filter(|note| !note.is_empty());
        current.work.token.cancel();
    }

    /// Start the next unit of work if `work` is still the current one, reporting the interrupt
    /// that stopped it. Returns whether it did, so an interrupt is reported once.
    pub(crate) fn end(&self, work: &Work) -> bool {
        let mut current = self.current.lock();
        if current.work.number != work.number {
            return false;
        }
        let note = current.note.take();
        self.reported.lock().push(note);
        current.work = self.after(&current.work);
        true
    }

    /// Start the next unit of work, whatever the current one is. An interrupt of the current one
    /// is not reported, and its note is dropped.
    pub(crate) fn restart(&self) {
        let mut current = self.current.lock();
        current.note = None;
        current.work = self.after(&current.work);
    }

    /// Whether an interrupt has been reported and not taken.
    pub(crate) fn has_reported(&self) -> bool {
        !self.reported.lock().is_empty()
    }

    /// The notes of the interrupts reported since the last call, in order.
    pub(crate) fn take_reported(&self) -> Vec<Option<Content>> {
        std::mem::take(&mut *self.reported.lock())
    }

    fn after(&self, work: &Work) -> Work {
        Work { number: work.number + 1, token: self.agent.child_token() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::text_content;

    #[test]
    fn an_interrupt_reaches_only_the_current_work() {
        let agent = CancellationToken::new();
        let interrupts = Interrupts::new(agent.clone());
        let first = interrupts.current();
        interrupts.interrupt(None);
        assert!(first.token.is_cancelled());

        assert!(interrupts.end(&first));
        let second = interrupts.current();
        assert!(!second.token.is_cancelled());
        assert!(!interrupts.end(&first), "a unit of work ends only once");
        assert_eq!(interrupts.current().number, second.number);
        assert_eq!(interrupts.take_reported().len(), 1);

        interrupts.restart();
        interrupts.interrupt(None);
        assert!(!second.token.is_cancelled());
        agent.cancel();
        assert!(interrupts.current().token.is_cancelled(), "the agent's cancel reaches every unit");
    }

    #[test]
    fn the_first_note_stays_and_a_restart_drops_it() {
        let interrupts = Interrupts::new(CancellationToken::new());
        let work = interrupts.current();
        interrupts.interrupt(Some(text_content("first")));
        interrupts.interrupt(Some(text_content("second")));
        assert!(interrupts.end(&work));
        let reported = interrupts.take_reported();
        let [Some(note)] = reported.as_slice() else { panic!("{reported:?}") };
        assert_eq!(crate::content::render_text(note), "first");
        assert!(!interrupts.has_reported());

        interrupts.interrupt(Some(text_content("dropped")));
        interrupts.restart();
        let work = interrupts.current();
        interrupts.interrupt(Some(Vec::new()));
        assert!(interrupts.end(&work));
        assert!(matches!(interrupts.take_reported().as_slice(), [None]), "an empty note is none");
    }
}
