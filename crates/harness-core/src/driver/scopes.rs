//! Scopes: what ends together under an agent.
//!
//! The agent has a root scope, and each middleware chain and tool call has one inside it. A scope
//! holds the sub-agents spawned under it and the tool calls invoked from it. Stopping one stops the
//! scopes inside it too, and it is closed once all it holds has ended.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use std::task::Waker;

use harness_kernel::Cause;
use tokio_util::sync::CancellationToken;

use super::Driver;
use super::Launch;
use super::Waiting;
use crate::after::After;
use crate::error::CancelCause;
use crate::error::Error;
use crate::id::AgentId;

/// Names a scope of one agent. A scope inside another has the greater id.
pub(crate) type ScopeId = u64;

/// The agent's own scope.
pub(crate) const ROOT: ScopeId = 0;

/// An agent's open scopes.
pub(super) struct Scopes {
    open: BTreeMap<ScopeId, Scope>,
    next: ScopeId,
}

struct Scope {
    parent: Option<ScopeId>,
    token: CancellationToken,
    stopped: Option<Cause>,
    /// What it holds that has not ended, that of the scopes inside it included.
    held: usize,
    /// The scopes directly inside it.
    inside: usize,
    /// The sub-agents spawned directly under it.
    agents: Vec<Arc<Driver>>,
    /// Who waits for it to hold nothing.
    closer: Option<Waker>,
    /// Its guard is gone, so it is forgotten once empty.
    left: bool,
}

impl Scope {
    fn new(parent: Option<ScopeId>, token: CancellationToken, stopped: Option<Cause>) -> Self {
        Self {
            parent,
            token,
            stopped,
            held: 0,
            inside: 0,
            agents: Vec::new(),
            closer: None,
            left: false,
        }
    }
}

impl Scopes {
    /// The root scope alone, which `token` stops.
    pub(super) fn new(token: CancellationToken) -> Self {
        Self { open: BTreeMap::from([(ROOT, Scope::new(None, token, None))]), next: ROOT + 1 }
    }

    /// Open a scope inside `parent`, which is open.
    pub(super) fn open(&mut self, parent: ScopeId) -> ScopeId {
        let id = self.next;
        self.next += 1;
        let outer = self.get(parent);
        outer.inside += 1;
        let scope = Scope::new(Some(parent), outer.token.child_token(), outer.stopped);
        self.open.insert(id, scope);
        id
    }

    fn get(&mut self, id: ScopeId) -> &mut Scope {
        self.open.get_mut(&id).expect("a scope stays open while something refers to it")
    }

    pub(super) fn token(&mut self, id: ScopeId) -> CancellationToken {
        self.get(id).token.clone()
    }

    pub(super) fn is_empty(&self, id: ScopeId) -> bool {
        self.open.get(&id).is_none_or(|scope| scope.held == 0)
    }

    /// What stopped the scope. One that is forgotten was stopped when it was left.
    fn stopped(&self, id: ScopeId) -> Option<Cause> {
        self.open.get(&id).map_or(Some(Cause::Cancelled), |scope| scope.stopped)
    }

    /// Stop scope `id`, the scopes inside it, and the sub-agents of each, for `cause`. A scope
    /// already stopped keeps its cause, and so do its sub-agents.
    pub(super) fn stop(&mut self, id: ScopeId, cause: Cause, after: &mut After) {
        let Some(scope) = self.open.get(&id) else { return };
        if scope.stopped.is_none() {
            after.cancel(scope.token.clone());
        }
        let mut stopped = vec![id];
        for (inner, scope) in self.open.range_mut(id..) {
            if *inner != id && !scope.parent.is_some_and(|parent| stopped.contains(&parent)) {
                continue;
            }
            stopped.push(*inner);
            if scope.stopped.is_none() {
                scope.stopped = Some(cause);
                for agent in &scope.agents {
                    agent.stop_with(cause, after);
                }
            }
        }
    }

    /// Keep scope `id` and those around it from closing.
    fn hold(&mut self, id: ScopeId) {
        let mut at = Some(id);
        while let Some(id) = at {
            let scope = self.get(id);
            scope.held += 1;
            at = scope.parent;
        }
    }

    fn release(&mut self, id: ScopeId, after: &mut After) {
        let mut at = Some(id);
        while let Some(id) = at {
            let scope = self.get(id);
            scope.held -= 1;
            if scope.held == 0 {
                after.wake(scope.closer.take());
            }
            at = scope.parent;
        }
        self.forget(id);
    }

    /// Stop scope `id`, whose guard is gone, and forget it once it is empty.
    pub(super) fn leave(&mut self, id: ScopeId, after: &mut After) {
        self.stop(id, Cause::Cancelled, after);
        self.get(id).left = true;
        self.forget(id);
    }

    /// Forget scope `id` if nothing refers to it, then those around it that this leaves so.
    fn forget(&mut self, id: ScopeId) {
        let mut at = Some(id);
        while let Some(id) = at {
            let scope = self.get(id);
            if !scope.left || scope.held > 0 || scope.inside > 0 {
                return;
            }
            at = scope.parent;
            self.open.remove(&id);
            if let Some(parent) = at {
                self.get(parent).inside -= 1;
            }
        }
    }
}

/// Something under a scope that has not ended: a sub-agent, one being spawned, or an invoked tool
/// call. The scope closes only once this is dropped.
pub(crate) struct Held {
    driver: Arc<Driver>,
    scope: ScopeId,
    token: CancellationToken,
    /// The sub-agent, once it has started.
    agent: Option<AgentId>,
}

impl Held {
    /// The token that is cancelled when the scope stops.
    pub(crate) fn token(&self) -> &CancellationToken {
        &self.token
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.driver.with(|inner, after| {
            if let Some(agent) = self.agent {
                let agents = &mut inner.scopes.get(self.scope).agents;
                if let Some(at) = agents.iter().position(|other| other.id == agent) {
                    after.release(agents.swap_remove(at));
                }
            }
            inner.scopes.release(self.scope, after);
            inner.children_closed();
            inner.settle(after);
        });
    }
}

/// The scope of one middleware chain or tool call. Dropping it stops the scope.
pub(crate) struct CallScope {
    driver: Arc<Driver>,
    id: ScopeId,
}

impl CallScope {
    /// The guard of `id`, a scope of `driver`'s that has none.
    pub(crate) fn new(driver: Arc<Driver>, id: ScopeId) -> Self {
        Self { driver, id }
    }

    pub(crate) fn id(&self) -> ScopeId {
        self.id
    }

    /// Stop the scope and wait until all it holds has ended.
    pub(crate) async fn close(self) {
        self.driver.stop_scope(self.id, Cause::Cancelled);
        poll_fn(|cx| {
            self.driver.with(|inner, after| {
                let scope = inner.scopes.get(self.id);
                if scope.held == 0 {
                    return Poll::Ready(());
                }
                after.release(scope.closer.replace(cx.waker().clone()));
                Poll::Pending
            })
        })
        .await;
    }
}

impl Drop for CallScope {
    fn drop(&mut self) {
        self.driver.with(|inner, after| inner.scopes.leave(self.id, after));
    }
}

impl Driver {
    fn stop_scope(&self, scope: ScopeId, cause: Cause) {
        self.with(|inner, after| inner.scopes.stop(scope, cause, after));
    }

    /// Keep `scope` from closing. Fails with what stopped it if it is stopped.
    pub(crate) fn hold(self: &Arc<Self>, scope: ScopeId) -> Result<Held, Cause> {
        let token = self.with(|inner, after| {
            inner.shut_down(after);
            if let Some(cause) = inner.scopes.stopped(scope) {
                // A forgotten scope does not know that a shutdown ended the agent it was in.
                return Err(inner.state.stop().unwrap_or(cause));
            }
            inner.scopes.hold(scope);
            Ok(inner.scopes.token(scope))
        })?;
        Ok(Held { driver: self.clone(), scope, token, agent: None })
    }

    /// Start the agent as `launch` describes, under the scope that `held` holds. What answers the
    /// request is the end of its spawn or resume. A failure here changes nothing: the agent can be
    /// started another time.
    pub(crate) fn launch(
        self: &Arc<Self>,
        launch: Launch,
        held: Option<Held>,
    ) -> Result<Waiting, Error> {
        let op = match held {
            None => self.with(|inner, after| inner.launch(launch, after)),
            Some(mut held) => held.driver.clone().with(|outer, after| {
                // Under the parent's lock, so that a stop of the scope finds the agent there or
                // is seen here.
                let started = match outer.scopes.stopped(held.scope) {
                    Some(cause) => {
                        after.release(launch);
                        Err(CancelCause::from(outer.state.stop().unwrap_or(cause)).into())
                    }
                    None => {
                        let mut inner = self.inner.lock();
                        inner.launch(launch, after)
                    }
                };
                match started {
                    Ok(op) => {
                        outer.scopes.get(held.scope).agents.push(self.clone());
                        held.agent = Some(self.id);
                        self.inner.lock().held = Some(held);
                        Ok(op)
                    }
                    Err(error) => {
                        after.release(held);
                        Err(error)
                    }
                }
            }),
        };
        op.map(|op| Waiting::new(self.clone(), op))
    }

    /// Open a scope inside `scope`, which `held` keeps open.
    pub(crate) fn open_scope(self: &Arc<Self>, held: &Held) -> (CallScope, CancellationToken) {
        let (id, token) = self.with(|inner, _| {
            let id = inner.scopes.open(held.scope);
            (id, inner.scopes.token(id))
        });
        (CallScope::new(self.clone(), id), token)
    }
}
