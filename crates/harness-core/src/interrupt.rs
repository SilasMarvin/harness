use std::sync::Arc;

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::content::Content;
use crate::error::Error;
use crate::error::Result;
use crate::mailbox::InboxShared;

/// An agent's units of interruptible work, one at a time; see
/// [`AgentHandle::interrupt`](crate::AgentHandle::interrupt). Each has a token, a child of the
/// agent's, that the session's calls for it run under.
pub(crate) struct Interrupts {
    agent: CancellationToken,
    /// The agent's inbox. While it is open, an interrupt does nothing as the agent waits for
    /// input.
    inbox: Arc<InboxShared>,
    current: Mutex<Current>,
    /// The notes of interrupts a session call has reported and the session has not journaled, in
    /// the order they were reported; `None` for an interrupt without one.
    reported: Mutex<Vec<Option<Content>>>,
}

struct Current {
    work: Work,
    /// The note of the interrupt that stopped `work`, if it has one.
    note: Option<Content>,
    /// How many waits for input the agent is in.
    waiting: usize,
}

/// One unit of work: its token, and a number that tells it from the units before and after it.
#[derive(Clone)]
pub(crate) struct Work {
    number: u64,
    pub(crate) token: CancellationToken,
}

/// A wait for input, which lasts until this is dropped.
pub(crate) struct Waiting<'a>(&'a Interrupts);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.current.lock().waiting -= 1;
    }
}

impl Interrupts {
    /// Units of work under `agent`, starting with the first, for the agent with `inbox`.
    pub(crate) fn new(agent: CancellationToken, inbox: Arc<InboxShared>) -> Self {
        let work = Work { number: 0, token: agent.child_token() };
        Self {
            agent,
            inbox,
            current: Mutex::new(Current { work, note: None, waiting: 0 }),
            reported: Mutex::default(),
        }
    }

    pub(crate) fn current(&self) -> Work {
        self.current.lock().work.clone()
    }

    /// Interrupt the current unit of work with `note`, an empty one counting as none. Does
    /// nothing if it is already interrupted, so the first note stays, or while the agent waits
    /// for input with its inbox open.
    pub(crate) fn interrupt(&self, note: Option<Content>) {
        let mut current = self.current.lock();
        if current.work.token.is_cancelled() || (current.waiting > 0 && !self.inbox.is_closed()) {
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
        self.report(&mut current);
        true
    }

    /// Start a wait for input, lasting until the returned guard drops, and return the unit of
    /// work an interrupt during it stops. An interrupt that stopped the current unit before the
    /// wait, and that no session call reported, is reported now if the inbox is closed, failing
    /// with [`Error::Interrupted`]; if the inbox is open it is dropped, note included, and the
    /// next unit starts.
    pub(crate) fn wait(&self) -> Result<(Work, Waiting<'_>)> {
        let mut current = self.current.lock();
        if current.work.token.is_cancelled() && !self.agent.is_cancelled() {
            if self.inbox.is_closed() {
                self.report(&mut current);
                return Err(Error::Interrupted);
            }
            current.note = None;
            current.work = self.after(&current.work);
        }
        current.waiting += 1;
        Ok((current.work.clone(), Waiting(self)))
    }

    /// Whether the agent is waiting for input.
    pub(crate) fn waiting(&self) -> bool {
        self.current.lock().waiting > 0
    }

    /// Whether an interrupt has been reported and not taken.
    pub(crate) fn has_reported(&self) -> bool {
        !self.reported.lock().is_empty()
    }

    /// The notes of the interrupts reported since the last call, in order.
    pub(crate) fn take_reported(&self) -> Vec<Option<Content>> {
        std::mem::take(&mut *self.reported.lock())
    }

    /// Report the interrupt that stopped the current unit and start the next.
    fn report(&self, current: &mut Current) {
        self.reported.lock().push(current.note.take());
        current.work = self.after(&current.work);
    }

    fn after(&self, work: &Work) -> Work {
        Work { number: work.number + 1, token: self.agent.child_token() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::render_text;
    use crate::content::text_content;

    #[test]
    fn an_interrupt_reaches_only_the_current_work() {
        let agent = CancellationToken::new();
        let interrupts = Interrupts::new(agent.clone(), InboxShared::new());
        let first = interrupts.current();
        interrupts.interrupt(None);
        assert!(first.token.is_cancelled());

        assert!(interrupts.end(&first));
        let second = interrupts.current();
        assert!(!second.token.is_cancelled());
        assert!(!interrupts.end(&first), "a unit of work ends only once");
        assert_eq!(interrupts.current().number, second.number);
        assert_eq!(interrupts.take_reported().len(), 1);

        agent.cancel();
        assert!(interrupts.current().token.is_cancelled(), "the agent's cancel reaches every unit");
    }

    #[test]
    fn the_first_note_stays_and_a_wait_with_the_inbox_open_drops_it() {
        let interrupts = Interrupts::new(CancellationToken::new(), InboxShared::new());
        let work = interrupts.current();
        interrupts.interrupt(Some(text_content("first")));
        interrupts.interrupt(Some(text_content("second")));
        assert!(interrupts.end(&work));
        let reported = interrupts.take_reported();
        let [Some(note)] = reported.as_slice() else { panic!("{reported:?}") };
        assert_eq!(render_text(note), "first");
        assert!(!interrupts.has_reported());

        interrupts.interrupt(Some(text_content("dropped")));
        let (work, waiting) = interrupts.wait().expect("the inbox is open");
        assert!(!work.token.is_cancelled(), "the wait started the next unit");
        assert!(interrupts.waiting());
        interrupts.interrupt(Some(text_content("ignored")));
        assert!(!work.token.is_cancelled(), "an interrupt while waiting does nothing");
        drop(waiting);
        assert!(!interrupts.waiting());

        interrupts.interrupt(Some(Vec::new()));
        assert!(interrupts.end(&work));
        assert!(matches!(interrupts.take_reported().as_slice(), [None]), "an empty note is none");
    }

    #[test]
    fn with_the_inbox_closed_a_wait_reports_the_interrupt() {
        let inbox = InboxShared::new();
        let interrupts = Interrupts::new(CancellationToken::new(), inbox.clone());
        inbox.close();
        interrupts.interrupt(Some(text_content("before")));
        assert!(matches!(interrupts.wait(), Err(Error::Interrupted)));
        let reported = interrupts.take_reported();
        let [Some(note)] = reported.as_slice() else { panic!("{reported:?}") };
        assert_eq!(render_text(note), "before");

        let (work, _waiting) = interrupts.wait().expect("nothing is left to report");
        interrupts.interrupt(None);
        assert!(work.token.is_cancelled(), "an interrupt reaches a wait on a closed inbox");
    }
}
