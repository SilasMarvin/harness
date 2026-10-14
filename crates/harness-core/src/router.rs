use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use parking_lot::RwLock;

use crate::cancel::CancelScope;
use crate::error::Error;
use crate::error::Result;
use crate::id::AgentId;
use crate::interrupt::Interrupts;
use crate::mailbox::Delivery;
use crate::mailbox::Route;
use crate::mailbox::unreachable_as_unknown;

/// The runtime's map from id to inbox, and to the controls of the agent behind it. An inbox is
/// registered when its id is reserved and unregistered when its owner stops.
#[derive(Default)]
pub(crate) struct Router {
    routes: RwLock<HashMap<AgentId, Registered>>,
}

struct Registered {
    route: Route,
    owner: Owner,
}

/// What an id is registered for.
#[derive(Clone)]
pub(crate) enum Owner {
    /// A mailbox reserved for an agent not yet spawned.
    Reserved,
    /// An [`Endpoint`](crate::Endpoint).
    Endpoint,
    /// A running agent.
    Agent(Control),
}

/// What other code can do to a running agent besides messaging it.
#[derive(Clone)]
pub(crate) struct Control {
    pub(crate) scope: CancelScope,
    pub(crate) interrupts: Arc<Interrupts>,
}

impl Router {
    /// Route deliveries for `id` to `route`, as a reserved mailbox. Fails with
    /// [`Error::DuplicateAgent`] when `id` is already registered.
    pub(crate) fn register(&self, id: AgentId, route: Route) -> Result<()> {
        match self.routes.write().entry(id) {
            Entry::Occupied(_) => Err(Error::DuplicateAgent(id)),
            Entry::Vacant(slot) => {
                slot.insert(Registered { route, owner: Owner::Reserved });
                Ok(())
            }
        }
    }

    /// Record what `id`, registered, is registered for.
    pub(crate) fn set_owner(&self, id: AgentId, owner: Owner) {
        if let Some(registered) = self.routes.write().get_mut(&id) {
            registered.owner = owner;
        }
    }

    /// Remove the route for `id`, if any.
    pub(crate) fn unregister(&self, id: AgentId) {
        self.routes.write().remove(&id);
    }

    /// The route for `id`. Fails with [`Error::UnknownAgent`] when there is none.
    pub(crate) fn route(&self, id: AgentId) -> Result<Route> {
        self.routes.read().get(&id).map(|r| r.route.clone()).ok_or(Error::UnknownAgent(id))
    }

    /// The controls of agent `id`. Fails with [`Error::UnknownAgent`] when no agent is running
    /// at `id`.
    fn control(&self, id: AgentId) -> Result<Control> {
        match self.routes.read().get(&id).map(|r| &r.owner) {
            Some(Owner::Agent(control)) => Ok(control.clone()),
            _ => Err(Error::UnknownAgent(id)),
        }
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

    /// Close the inbox of every endpoint.
    pub(crate) fn close_endpoints(&self) {
        for registered in self.routes.read().values() {
            if let Owner::Endpoint = registered.owner {
                registered.route.close();
            }
        }
    }

    /// Cancel agent `to` and its descendants. Fails with [`Error::UnknownAgent`] when no agent is
    /// running at `to`.
    pub(crate) fn cancel(&self, to: AgentId) -> Result<()> {
        self.control(to)?.scope.cancel();
        Ok(())
    }

    /// Interrupt the work agent `to` has in progress. Fails with [`Error::UnknownAgent`] when no
    /// agent is running at `to`.
    pub(crate) fn interrupt(&self, to: AgentId) -> Result<()> {
        self.control(to)?.interrupts.interrupt();
        Ok(())
    }
}
