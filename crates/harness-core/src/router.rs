use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use parking_lot::Mutex;
use parking_lot::RwLock;

use crate::cancel::CancelScope;
use crate::content::Content;
use crate::cx::AgentInfo;
use crate::error::Error;
use crate::error::Result;
use crate::executor::Executor;
use crate::harness::LiveAgent;
use crate::id::AgentId;
use crate::interrupt::Interrupts;
use crate::mailbox::Delivery;
use crate::mailbox::Route;
use crate::mailbox::closed_as_unreachable;

tokio::task_local! {
    /// The agent whose policy, or one of whose tool calls, runs on this task: its requests made
    /// here block it, so the router counts their waits.
    pub(crate) static AGENT_TASK: AgentId;
}

/// The runtime's map from id to inbox, and to the controls of the agent behind it. An inbox is
/// registered when its id is reserved and unregistered when its owner stops.
pub(crate) struct Router {
    routes: RwLock<HashMap<AgentId, Registered>>,
    /// For each agent with requests pending, the agents they wait on, once per request.
    waits: Mutex<HashMap<AgentId, Vec<AgentId>>>,
    /// Runs the runtime's tasks and times its requests.
    pub(crate) executor: Arc<dyn Executor>,
}

struct Registered {
    route: Route,
    owner: Owner,
}

/// What an id is registered for.
#[derive(Clone)]
pub(crate) enum Owner {
    /// An inbox reserved for an agent not yet spawned.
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
    pub(crate) info: Arc<AgentInfo>,
}

impl Router {
    pub(crate) fn new(executor: Arc<dyn Executor>) -> Self {
        Self { routes: RwLock::default(), waits: Mutex::default(), executor }
    }

    /// Route deliveries for `id` to `route`, as a reserved inbox. Fails with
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

    /// The route for `id`. Fails with [`Error::Unreachable`] when there is none.
    pub(crate) fn route(&self, id: AgentId) -> Result<Route> {
        self.routes.read().get(&id).map(|r| r.route.clone()).ok_or(Error::Unreachable(id))
    }

    /// The controls of agent `id`. Fails with [`Error::Unreachable`] when no agent is running
    /// at `id`.
    fn control(&self, id: AgentId) -> Result<Control> {
        match self.routes.read().get(&id).map(|r| &r.owner) {
            Some(Owner::Agent(control)) => Ok(control.clone()),
            _ => Err(Error::Unreachable(id)),
        }
    }

    /// Fails with [`Error::Unreachable`] when `to` has no route or its inbox no longer accepts
    /// deliveries, and with [`Error::RequestWithdrawn`] for a reply nobody waits for.
    pub(crate) fn deliver(&self, to: AgentId, delivery: Delivery) -> Result<()> {
        self.route(to)?.push(delivery).map_err(|e| closed_as_unreachable(e, to))
    }

    /// Close the inbox of `to`. Fails with [`Error::Unreachable`] when `to` has no route.
    pub(crate) fn close(&self, to: AgentId) -> Result<()> {
        self.route(to)?.close();
        Ok(())
    }

    /// Record that `from` waits on a request to `to` until the returned guard drops. Fails with
    /// [`Error::RequestCycle`] when `to` already waits on `from`, directly or through other
    /// agents.
    pub(crate) fn wait(&self, from: AgentId, to: AgentId) -> Result<Wait<'_>> {
        let mut waits = self.waits.lock();
        if let Some(path) = path(&waits, to, from) {
            return Err(Error::RequestCycle(std::iter::once(from).chain(path).collect()));
        }
        waits.entry(from).or_default().push(to);
        Ok(Wait { router: self, from, to })
    }

    /// Close the inbox of every endpoint.
    pub(crate) fn close_endpoints(&self) {
        for registered in self.routes.read().values() {
            if let Owner::Endpoint = registered.owner {
                registered.route.close();
            }
        }
    }

    /// Every running agent, sorted by id.
    pub(crate) fn live_agents(&self) -> Vec<LiveAgent> {
        let mut live: Vec<LiveAgent> = self
            .routes
            .read()
            .values()
            .filter_map(|registered| match &registered.owner {
                Owner::Agent(control) => Some(control.info.live(control.interrupts.waiting())),
                _ => None,
            })
            .collect();
        live.sort_by_key(|agent| agent.id);
        live
    }

    /// Cancel agent `to` and its descendants. Fails with [`Error::Unreachable`] when no agent is
    /// running at `to`.
    pub(crate) fn cancel(&self, to: AgentId) -> Result<()> {
        self.control(to)?.scope.cancel();
        Ok(())
    }

    /// Interrupt the work agent `to` has in progress, with `note`. Fails with
    /// [`Error::Unreachable`] when no agent is running at `to`.
    pub(crate) fn interrupt(&self, to: AgentId, note: Option<Content>) -> Result<()> {
        self.control(to)?.interrupts.interrupt(note);
        Ok(())
    }
}

/// A request's wait, recorded in the router until dropped.
pub(crate) struct Wait<'a> {
    router: &'a Router,
    from: AgentId,
    to: AgentId,
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let mut waits = self.router.waits.lock();
        if let Some(targets) = waits.get_mut(&self.from) {
            if let Some(at) = targets.iter().position(|t| *t == self.to) {
                targets.swap_remove(at);
            }
            if targets.is_empty() {
                waits.remove(&self.from);
            }
        }
    }
}

/// The agents from `start` to `end`, `end` excluded, along the waits, if `start` waits on `end`
/// directly or through other agents.
fn path(
    waits: &HashMap<AgentId, Vec<AgentId>>,
    start: AgentId,
    end: AgentId,
) -> Option<Vec<AgentId>> {
    let mut came_from = HashMap::from([(start, start)]);
    let mut queue = std::collections::VecDeque::from([start]);
    while let Some(agent) = queue.pop_front() {
        for &next in waits.get(&agent).into_iter().flatten() {
            if next == end {
                let mut path = vec![agent];
                let mut at = agent;
                while at != start {
                    at = came_from[&at];
                    path.push(at);
                }
                path.reverse();
                return Some(path);
            }
            if let Entry::Vacant(slot) = came_from.entry(next) {
                slot.insert(agent);
                queue.push_back(next);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_that_closes_a_cycle_fails_and_names_it() {
        let router = Router::new(Arc::new(crate::TokioExecutor));
        let [a, b, c] = [AgentId::new(), AgentId::new(), AgentId::new()];
        let ab = router.wait(a, b).unwrap();
        let _bc = router.wait(b, c).unwrap();
        let err = router.wait(c, a).err().unwrap();
        assert!(matches!(&err, Error::RequestCycle(cycle) if *cycle == [c, a, b]), "{err:?}");
        let ac = router.wait(a, c).unwrap();

        drop(ab);
        let err = router.wait(c, a).err().unwrap();
        assert!(matches!(&err, Error::RequestCycle(cycle) if *cycle == [c, a]), "{err:?}");
        drop(ac);
        let _ca = router.wait(c, a).unwrap();
        assert!(!router.waits.lock().contains_key(&a), "a dropped wait is forgotten");
    }
}
