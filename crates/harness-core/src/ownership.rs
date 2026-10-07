use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::sync::watch;

use crate::AgentHandle;
use crate::Error;
use crate::Message;
use crate::Result;
use crate::cancel::CancelScope;

/// A cancellation lease on an agent. Dropping it cancels the agent and descendants;
/// unlike an AgentHandle it cannot detach them.
#[derive(Clone)]
pub struct AgentLease {
    pub(crate) scope: CancelScope,
    pub(crate) finished: watch::Receiver<Option<Result<Arc<Message>>>>,
}

impl AgentLease {
    /// Cancel this agent and its descendants.
    pub fn cancel(&self) {
        self.scope.cancel();
    }

    /// Wait until the agent has finished its journal and released its route.
    pub async fn wait(&mut self) -> Result<()> {
        loop {
            if let Some(result) = self.finished.borrow_and_update().clone() {
                return result.map(|_| ());
            }
            self.finished
                .changed()
                .await
                .map_err(|_| Error::Join("agent completion lost".into()))?;
        }
    }
}

impl Drop for AgentLease {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// A handle to agents owned by a context created with
/// [`Cx::with_owned_agents`](crate::Cx::with_owned_agents).
/// Non-detached descendants inherit the scope. Use [`cancel_and_wait`](Self::cancel_and_wait)
/// to stop owned agents and observe every completion, including journal failures.
#[derive(Clone)]
pub struct OwnedAgents(Arc<Inner>);

struct Inner {
    max: usize,
    parent: Option<OwnedAgents>,
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    closed: bool,
    reserved: usize,
    agents: Vec<AgentLease>,
}

impl OwnedAgents {
    pub(crate) fn new(max: usize) -> Self {
        Self(Arc::new(Inner {
            max,
            parent: None,
            state: Mutex::new(State::default()),
            changed: Notify::new(),
        }))
    }

    pub(crate) fn child(&self, max: usize) -> Self {
        Self(Arc::new(Inner {
            max,
            parent: Some(self.clone()),
            state: Mutex::new(State::default()),
            changed: Notify::new(),
        }))
    }

    /// Stop new spawns and synchronously cancel all registered agents.
    pub fn cancel(&self) {
        let mut state = self.0.state.lock();
        state.closed = true;
        for agent in &state.agents {
            agent.cancel();
        }
        self.0.changed.notify_waiters();
    }

    /// Cancel and wait for completion, including spawns already reserved. Return
    /// every agent's result so the caller decides how to handle cancellation.
    pub async fn cancel_and_wait(&self) -> Vec<Result<()>> {
        self.cancel();
        let mut results = Vec::new();
        let mut waited = 0;
        loop {
            let mut changed = Box::pin(self.0.changed.notified());
            changed.as_mut().enable();
            let (agents, reserved) = {
                let state = self.0.state.lock();
                (state.agents[waited..].to_vec(), state.reserved)
            };
            if agents.is_empty() && reserved == 0 {
                return results;
            }
            for mut agent in agents {
                agent.cancel();
                results.push(agent.wait().await);
                waited += 1;
            }
            if reserved != 0 {
                changed.await;
            }
        }
    }

    pub(crate) fn reserve(&self) -> Result<Reservation> {
        let mut state = self.0.state.lock();
        if state.closed {
            return Err(Error::Cancelled);
        }
        // Finished leases remain until cleanup so their fatal results are not lost.
        if state.agents.len() + state.reserved >= self.0.max {
            return Err(Error::Tool("owned agent count exceeds bound".into()));
        }
        state.reserved += 1;
        drop(state);
        let mut reservation = Reservation { owner: self.clone(), committed: false, parent: None };
        reservation.parent =
            self.0.parent.as_ref().map(|p| p.reserve().map(Box::new)).transpose()?;
        Ok(reservation)
    }
}

pub(crate) struct Reservation {
    owner: OwnedAgents,
    committed: bool,
    parent: Option<Box<Reservation>>,
}

impl Reservation {
    pub(crate) fn register(mut self, handle: &AgentHandle) {
        if let Some(parent) = self.parent.take() {
            (*parent).register(handle);
        }
        let lease = handle.lease();
        let mut state = self.owner.0.state.lock();
        if state.closed {
            lease.cancel();
        }
        state.agents.push(lease);
        state.reserved -= 1;
        self.committed = true;
        self.owner.0.changed.notify_waiters();
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.committed {
            self.owner.0.state.lock().reserved -= 1;
            self.owner.0.changed.notify_waiters();
        }
    }
}
