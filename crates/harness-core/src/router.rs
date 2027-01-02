use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use harness_kernel::Cause;
use parking_lot::RwLock;

use crate::ask::Wait;
use crate::ask::Waits;
use crate::content::Content;
use crate::driver::Driver;
use crate::error::Error;
use crate::error::Result;
use crate::executor::Executor;
use crate::foreign::Shared;
use crate::harness::LiveAgent;
use crate::id::AgentId;
use crate::interrupt::Interrupting;
use crate::mailbox::Delivery;
use crate::mailbox::DeliveryId;
use crate::mailbox::EndpointInbox;
use crate::watched::Signal;

tokio::task_local! {
    /// The agent whose policy, or one of whose tool calls, runs on this task: its requests made
    /// here block it, so their waits count toward a cycle.
    pub(crate) static AGENT_TASK: AgentId;
}

/// The runtime's map from id to what receives deliveries there. An agent is registered from when
/// its id is reserved until it is over.
pub(crate) struct Router {
    routes: RwLock<HashMap<AgentId, Route>>,
    waits: Arc<Waits>,
    /// Runs the runtime's tasks and times its waits.
    pub(crate) executor: Shared<dyn Executor>,
}

/// What is registered at an id.
#[derive(Clone)]
pub(crate) enum Route {
    /// An agent, or an inbox reserved for one.
    Agent(Arc<Driver>),
    /// An [`Endpoint`](crate::Endpoint)'s inbox.
    Endpoint(Arc<EndpointInbox>),
}

impl Route {
    /// Queue `delivery`. Fails with [`Error::Unreachable`] once the inbox is closed: a sender sees
    /// a closed inbox the same as a missing one.
    pub(crate) fn deliver(&self, delivery: Delivery) -> Result<DeliveryId> {
        let (id, queued) = match self {
            Route::Agent(driver) => (driver.id, driver.deliver(delivery)),
            Route::Endpoint(inbox) => (inbox.id, inbox.deliver(delivery)),
        };
        queued.map_err(|_| Error::Unreachable(id))
    }

    /// Fires once nothing is behind the route to answer a request.
    pub(crate) fn over(&self) -> &Signal {
        match self {
            Route::Agent(driver) => &driver.over,
            Route::Endpoint(inbox) => &inbox.over,
        }
    }

    fn close(&self) {
        match self {
            Route::Agent(driver) => driver.close_inbox(),
            Route::Endpoint(inbox) => inbox.close(),
        }
    }
}

impl Router {
    pub(crate) fn new(executor: Shared<dyn Executor>) -> Self {
        Self { routes: RwLock::default(), waits: Arc::default(), executor }
    }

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

    /// Remove the route of the endpoint at `id`.
    pub(crate) fn unregister(&self, id: AgentId) {
        let removed = self.routes.write().remove(&id);
        // Dropped only now that the lock is free.
        drop(removed);
    }

    /// Remove `driver`'s route, unless its id is another's by now, and `publish` its end before
    /// anyone can register the id again: whoever sees the end finds the id free, and whatever
    /// happens next under the id is published after it.
    pub(crate) fn retire(&self, driver: &Driver, publish: impl FnOnce()) -> Option<Route> {
        let mut routes = self.routes.write();
        let its = |route: &Route| matches!(route, Route::Agent(at) if std::ptr::eq(&**at, driver));
        let retired = match routes.get(&driver.id).is_some_and(its) {
            true => routes.remove(&driver.id),
            false => None,
        };
        publish();
        retired
    }

    /// The route for `id`. Fails with [`Error::Unreachable`] when there is none.
    pub(crate) fn route(&self, id: AgentId) -> Result<Route> {
        self.routes.read().get(&id).cloned().ok_or(Error::Unreachable(id))
    }

    /// The agent running at `id`. Fails with [`Error::Unreachable`] when there is none.
    fn agent(&self, id: AgentId) -> Result<Arc<Driver>> {
        match self.route(id)? {
            Route::Agent(driver) if driver.is_started() => Ok(driver),
            _ => Err(Error::Unreachable(id)),
        }
    }

    /// Queue `delivery` at `to`. Fails with [`Error::Unreachable`] when nothing there accepts
    /// deliveries.
    pub(crate) fn deliver(&self, to: AgentId, delivery: Delivery) -> Result<DeliveryId> {
        self.route(to)?.deliver(delivery)
    }

    /// Close the inbox of `to`. Fails with [`Error::Unreachable`] when `to` has no route.
    pub(crate) fn close(&self, to: AgentId) -> Result<()> {
        self.route(to)?.close();
        Ok(())
    }

    /// Record that `from` waits on a request to `to`; see [`Waits::wait`].
    pub(crate) fn wait(&self, from: AgentId, to: AgentId) -> Result<Wait> {
        self.waits.wait(from, to)
    }

    /// Everything registered. What is done with it runs without the lock.
    fn all(&self) -> Vec<Route> {
        self.routes.read().values().cloned().collect()
    }

    /// Close the inbox of every endpoint.
    pub(crate) fn close_endpoints(&self) {
        for route in self.all() {
            if let Route::Endpoint(inbox) = route {
                inbox.close();
            }
        }
    }

    /// Stop every agent for a shutdown, and end every inbox that no agent has taken.
    pub(crate) fn shut_down(&self) {
        for route in self.all() {
            if let Route::Agent(driver) = route {
                driver.stop(Cause::ShutDown);
                driver.end_unstarted();
            }
        }
    }

    /// Every running agent, sorted by id.
    pub(crate) fn live_agents(&self) -> Vec<LiveAgent> {
        let mut live: Vec<LiveAgent> = Vec::new();
        for route in self.all() {
            if let Route::Agent(driver) = route {
                live.extend(driver.listed());
            }
        }
        live.sort_by_key(|agent| agent.id);
        live
    }

    /// Cancel agent `to` and its descendants. Fails with [`Error::Unreachable`] when no agent is
    /// running at `to`.
    pub(crate) fn cancel(&self, to: AgentId) -> Result<()> {
        self.agent(to)?.cancel();
        Ok(())
    }

    /// Interrupt the work agent `to` has in progress, or its work that serves `delivery`, with
    /// `note`. Fails with [`Error::Unreachable`] when no agent is running at `to`.
    pub(crate) fn interrupt(
        &self,
        to: AgentId,
        delivery: Option<DeliveryId>,
        note: Option<Content>,
    ) -> Interrupting {
        match self.agent(to) {
            Ok(agent) => agent.interrupt(delivery, note),
            Err(error) => Interrupting::refused(error),
        }
    }
}
