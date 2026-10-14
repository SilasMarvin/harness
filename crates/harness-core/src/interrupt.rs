use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

/// An agent's units of interruptible work, one at a time; see
/// [`AgentHandle::interrupt`](crate::AgentHandle::interrupt). Each has a token, a child of the
/// agent's, that the session's calls for it run under.
pub(crate) struct Interrupts {
    agent: CancellationToken,
    current: Mutex<Work>,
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
        let first = Work { number: 0, token: agent.child_token() };
        Self { agent, current: Mutex::new(first) }
    }

    pub(crate) fn current(&self) -> Work {
        self.current.lock().clone()
    }

    /// Interrupt the current unit of work.
    pub(crate) fn interrupt(&self) {
        let token = self.current.lock().token.clone();
        token.cancel();
    }

    /// Start the next unit of work if `work` is still the current one.
    pub(crate) fn end(&self, work: &Work) {
        let mut current = self.current.lock();
        if current.number == work.number {
            *current = self.after(&current);
        }
    }

    /// Start the next unit of work, whatever the current one is.
    pub(crate) fn restart(&self) {
        let mut current = self.current.lock();
        *current = self.after(&current);
    }

    fn after(&self, work: &Work) -> Work {
        Work { number: work.number + 1, token: self.agent.child_token() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupt_reaches_only_the_current_work() {
        let agent = CancellationToken::new();
        let interrupts = Interrupts::new(agent.clone());
        let first = interrupts.current();
        interrupts.interrupt();
        assert!(first.token.is_cancelled());

        interrupts.end(&first);
        let second = interrupts.current();
        assert!(!second.token.is_cancelled());
        interrupts.end(&first);
        assert_eq!(interrupts.current().number, second.number, "a unit of work ends only once");

        interrupts.restart();
        interrupts.interrupt();
        assert!(!second.token.is_cancelled());
        agent.cancel();
        assert!(interrupts.current().token.is_cancelled(), "the agent's cancel reaches every unit");
    }
}
