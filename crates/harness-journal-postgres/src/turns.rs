use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt;
use futures::channel::oneshot;
use futures::future::Shared;
use harness_core::AgentId;
use parking_lot::Mutex;

/// Puts the appends of each agent in the order they were asked for.
#[derive(Default)]
pub(crate) struct Turns(Mutex<Queues>);

#[derive(Default)]
struct Queues {
    next: u64,
    /// The last turn taken for each agent, and what completes when it ends.
    last: HashMap<AgentId, (u64, Shared<oneshot::Receiver<()>>)>,
}

/// One append's place among those of its agents, given up on drop.
pub(crate) struct Turn {
    turns: Arc<Turns>,
    number: u64,
    agents: Vec<AgentId>,
    earlier: Vec<Shared<oneshot::Receiver<()>>>,
    /// Dropping it ends the turn.
    _end: oneshot::Sender<()>,
}

impl Turns {
    /// A turn after every one taken so far for any of `agents`.
    pub(crate) fn take(self: &Arc<Self>, agents: Vec<AgentId>) -> Turn {
        let (end, ended) = oneshot::channel();
        let ended = ended.shared();
        let mut queues = self.0.lock();
        let number = queues.next;
        queues.next += 1;
        let earlier = agents
            .iter()
            .filter_map(|agent| queues.last.insert(*agent, (number, ended.clone())))
            .map(|(_, ended)| ended)
            .collect();
        Turn { turns: self.clone(), number, agents, earlier, _end: end }
    }
}

impl Turn {
    /// Waits until every earlier turn of its agents has ended.
    pub(crate) async fn come(&mut self) {
        for earlier in self.earlier.drain(..) {
            // Fails because its sender is dropped, which is how a turn ends.
            let _ = earlier.await;
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut queues = self.turns.0.lock();
        for agent in &self.agents {
            if queues.last.get(agent).is_some_and(|(number, _)| *number == self.number) {
                queues.last.remove(agent);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_comes_once_every_earlier_one_of_its_agents_has_ended() {
        let turns = Arc::<Turns>::default();
        let (a, b, c) = (AgentId::new(), AgentId::new(), AgentId::new());
        let first = turns.take(vec![a]);
        let mut both = turns.take(vec![a, b]);
        let mut last = turns.take(vec![b]);
        let mut other = turns.take(vec![c]);
        assert!(other.come().now_or_never().is_some());
        assert!(last.come().now_or_never().is_none(), "it is behind a turn that has not come");
        drop(first);
        assert!(both.come().now_or_never().is_some());
        drop(both);
        assert!(last.come().now_or_never().is_some());
        drop((last, other));
        assert!(turns.0.lock().last.is_empty(), "ended turns are forgotten");
    }
}
