use std::collections::HashMap;
use std::collections::hash_map::Entry;

use parking_lot::RwLock;

use crate::error::Error;
use crate::error::Result;
use crate::id::AgentId;
use crate::mailbox::Delivery;
use crate::mailbox::Route;
use crate::mailbox::unreachable_as_unknown;

/// The runtime's map from id to inbox. An inbox is registered when its id is reserved and
/// unregistered when its owner stops.
#[derive(Default)]
pub(crate) struct Router {
    routes: RwLock<HashMap<AgentId, Route>>,
}

impl Router {
    /// Route deliveries for `id` to `route`. Fails with [`Error::DuplicateAgent`] when `id` is
    /// already registered.
    pub(crate) fn register(&self, id: AgentId, route: Route) -> Result<()> {
        match self.routes.write().entry(id) {
            Entry::Occupied(_) => Err(Error::DuplicateAgent(id)),
            Entry::Vacant(slot) => {
                slot.insert(route);
                Ok(())
            }
        }
    }

    /// Remove the route for `id`, if any.
    pub(crate) fn unregister(&self, id: AgentId) {
        self.routes.write().remove(&id);
    }

    /// The route for `id`. Fails with [`Error::UnknownAgent`] when there is none.
    pub(crate) fn route(&self, id: AgentId) -> Result<Route> {
        self.routes.read().get(&id).cloned().ok_or(Error::UnknownAgent(id))
    }

    /// Fails with [`Error::UnknownAgent`] when `to` has no route or its inbox no longer accepts
    /// deliveries, and with [`Error::RequestWithdrawn`] for a reply nobody waits for.
    pub(crate) fn deliver(&self, to: AgentId, delivery: Delivery) -> Result<()> {
        self.route(to)?.push(delivery).map_err(|e| unreachable_as_unknown(e, to))
    }

    /// Close the inbox of `to`. Fails with [`Error::UnknownAgent`] when `to` has no route.
    pub(crate) fn close(&self, to: AgentId) -> Result<()> {
        self.route(to)?.close();
        Ok(())
    }
}
