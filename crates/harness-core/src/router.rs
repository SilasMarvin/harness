use std::collections::HashMap;
use std::collections::hash_map::Entry;

use async_trait::async_trait;
use parking_lot::RwLock;

use crate::error::Error;
use crate::error::Result;
use crate::id::AgentId;
use crate::mailbox::Endpoint;
use crate::mailbox::Signal;

/// Delivers signals to agents by id. The runtime registers each agent's inbox when its id is
/// reserved and unregisters it when the agent finishes. Install a custom router with
/// [`HarnessBuilder::router`](crate::HarnessBuilder::router), for example one that forwards ids it
/// does not hold locally to another process.
#[async_trait]
pub trait Router: Send + Sync {
    /// Route signals for `id` to `endpoint`. Fails with [`Error::DuplicateAgent`] when `id` is
    /// already registered.
    fn register(&self, id: AgentId, endpoint: Endpoint) -> Result<()>;

    /// Remove the route for `id`, if any.
    fn unregister(&self, id: AgentId);

    /// Fails with [`Error::UnknownAgent`] when `to` has no route and [`Error::Closed`] when its
    /// inbox no longer accepts signals. A router that has a route but cannot reach the process
    /// holding `to` fails with [`Error::Unreachable`]: unlike the other two, it does not mean the
    /// agent is gone.
    async fn deliver(&self, to: AgentId, signal: Signal) -> Result<()>;
}

/// In-process router: a map from id to local inbox. The default router.
#[derive(Default)]
pub struct LocalRouter {
    endpoints: RwLock<HashMap<AgentId, Endpoint>>,
}

impl LocalRouter {
    /// A router with no routes.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Router for LocalRouter {
    fn register(&self, id: AgentId, endpoint: Endpoint) -> Result<()> {
        match self.endpoints.write().entry(id) {
            Entry::Occupied(_) => Err(Error::DuplicateAgent(id)),
            Entry::Vacant(slot) => {
                slot.insert(endpoint);
                Ok(())
            }
        }
    }

    fn unregister(&self, id: AgentId) {
        self.endpoints.write().remove(&id);
    }

    async fn deliver(&self, to: AgentId, signal: Signal) -> Result<()> {
        let endpoint = self.endpoints.read().get(&to).cloned().ok_or(Error::UnknownAgent(to))?;
        endpoint.push(signal)
    }
}
