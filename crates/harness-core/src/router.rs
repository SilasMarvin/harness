use std::collections::HashMap;
use std::collections::hash_map::Entry;

use parking_lot::RwLock;

use crate::error::Error;
use crate::error::Result;
use crate::id::AgentId;
use crate::mailbox::Endpoint;
use crate::mailbox::Signal;

/// The runtime's map from agent id to inbox. An agent's inbox is registered when its id is
/// reserved and unregistered when the agent finishes.
#[derive(Default)]
pub(crate) struct Router {
    endpoints: RwLock<HashMap<AgentId, Endpoint>>,
}

impl Router {
    /// Route signals for `id` to `endpoint`. Fails with [`Error::DuplicateAgent`] when `id` is
    /// already registered.
    pub(crate) fn register(&self, id: AgentId, endpoint: Endpoint) -> Result<()> {
        match self.endpoints.write().entry(id) {
            Entry::Occupied(_) => Err(Error::DuplicateAgent(id)),
            Entry::Vacant(slot) => {
                slot.insert(endpoint);
                Ok(())
            }
        }
    }

    /// Remove the route for `id`, if any.
    pub(crate) fn unregister(&self, id: AgentId) {
        self.endpoints.write().remove(&id);
    }

    /// Fails with [`Error::UnknownAgent`] when `to` has no route and [`Error::Closed`] when its
    /// inbox no longer accepts signals.
    pub(crate) fn deliver(&self, to: AgentId, signal: Signal) -> Result<()> {
        let endpoint = self.endpoints.read().get(&to).cloned().ok_or(Error::UnknownAgent(to))?;
        endpoint.push(signal)
    }
}
