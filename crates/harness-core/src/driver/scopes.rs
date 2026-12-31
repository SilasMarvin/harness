//! Scopes: what ends together under an agent.
//!
//! The agent has a root scope, and each middleware chain and tool call has one inside it. A scope
//! holds the sub-agents spawned under it and the tool calls invoked from it. Stopping one stops the
//! scopes inside it too, and it is closed once all it holds has ended.
//!
//! A tool call that must finish ([`Tool::must_finish`](crate::Tool::must_finish)) puts off a stop
//! of its scope, and of those around it but the root, until it has ended. A forced stop, which a
//! cancel and a shutdown are, waits for none.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use std::task::Waker;

use harness_kernel::Cause;
use harness_kernel::Phase;
use uuid::Uuid;

use super::Driver;
use super::Inner;
use super::Launch;
use super::Waiting;
use crate::after::After;
use crate::error::CancelCause;
use crate::error::Error;
use crate::harness::RuntimeShared;
use crate::watched::Stop;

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
    stop: Arc<Stop>,
    stopped: Option<Cause>,
    /// Its stop was forced.
    forced: bool,
    /// What it is to be stopped for once `finishing` is 0.
    put_off: Option<Cause>,
    /// It is the scope of a call that must finish.
    must_finish: bool,
    /// The scopes of such calls, itself and those inside it. Not counted for the root.
    finishing: usize,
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
    fn new(parent: Option<ScopeId>, stop: Arc<Stop>, stopped: Option<Cause>) -> Self {
        Self {
            parent,
            stop,
            stopped,
            forced: false,
            put_off: None,
            must_finish: false,
            finishing: 0,
            held: 0,
            inside: 0,
            agents: Vec::new(),
            closer: None,
            left: false,
        }
    }
}

impl Scopes {
    /// The root scope alone, whose stop fires `stop`.
    pub(super) fn new(stop: Arc<Stop>) -> Self {
        Self { open: BTreeMap::from([(ROOT, Scope::new(None, stop, None))]), next: ROOT + 1 }
    }

    /// Open a scope inside `parent`, which is open.
    pub(super) fn open(&mut self, parent: ScopeId) -> ScopeId {
        let id = self.next;
        self.next += 1;
        let outer = self.get(parent);
        outer.inside += 1;
        // Inside a stopped scope, it has that scope's stop, which has fired.
        let stop = if outer.stopped.is_some() { outer.stop.clone() } else { Arc::default() };
        let scope = Scope::new(Some(parent), stop, outer.stopped);
        self.open.insert(id, scope);
        id
    }

    fn get(&mut self, id: ScopeId) -> &mut Scope {
        self.open.get_mut(&id).expect("a scope stays open while something refers to it")
    }

    /// What fires when scope `id` stops.
    pub(super) fn stop_of(&mut self, id: ScopeId) -> Arc<Stop> {
        self.get(id).stop.clone()
    }

    pub(super) fn is_empty(&self, id: ScopeId) -> bool {
        self.open.get(&id).is_none_or(|scope| scope.held == 0)
    }

    /// What stopped the scope. One that is forgotten was stopped when it was left.
    fn stopped(&self, id: ScopeId) -> Option<Cause> {
        self.open.get(&id).map_or(Some(Cause::Cancelled), |scope| scope.stopped)
    }

    /// Stop scope `id`, the scopes inside it, and the sub-agents of each, for `cause`. A scope
    /// already stopped keeps its cause, and so do its sub-agents. Unless `force`, one with a call
    /// that must finish is left, with all inside it, to stop once that has ended.
    pub(super) fn stop(&mut self, id: ScopeId, cause: Cause, force: bool, after: &mut After) {
        // In order, as the scopes are.
        let mut stopped = Vec::new();
        for (inner, scope) in self.open.range_mut(id..) {
            let inside = |parent| stopped.binary_search(&parent).is_ok();
            if *inner != id && !scope.parent.is_some_and(inside) {
                continue;
            }
            if scope.finishing > 0 && !force {
                scope.put_off.get_or_insert(cause);
                continue;
            }
            stopped.push(*inner);
            let first = scope.stopped.is_none();
            if first {
                scope.stopped = scope.put_off.or(Some(cause));
                scope.stop.fire(after);
            }
            if first || force && !scope.forced {
                scope.forced = force;
                for agent in &scope.agents {
                    agent.told.tell(scope.stopped.unwrap_or(cause), force);
                    after.hear(agent.clone());
                }
            }
        }
    }

    /// If the root is stopped, stop by force what that left running.
    pub(super) fn force(&mut self, after: &mut After) {
        let root = self.get(ROOT);
        if let Some(cause) = root.stopped.filter(|_| !root.forced) {
            self.stop(ROOT, cause, true, after);
        }
    }

    /// Whether the call of scope `id`, which is not stopped, may finish whatever stops it but
    /// force. Once a stop is put off no other call may, except as part of one that does.
    fn must_finish(&mut self, id: ScopeId) -> bool {
        let mut at = Some(id);
        while let Some(id) = at {
            let scope = self.get(id);
            if scope.must_finish {
                break;
            }
            if scope.put_off.is_some() {
                return false;
            }
            at = scope.parent;
        }
        if !std::mem::replace(&mut self.get(id).must_finish, true) {
            self.around(id, |_, scope| scope.finishing += 1);
        }
        true
    }

    /// The call of scope `id` has ended, or may be stopped again. Returns whether it had to finish.
    fn finished(&mut self, id: ScopeId, after: &mut After) -> bool {
        let Some(scope) = self.open.get_mut(&id) else { return false };
        if !std::mem::take(&mut scope.must_finish) {
            return false;
        }
        let mut due = None;
        self.around(id, |id, scope| {
            scope.finishing -= 1;
            if scope.finishing == 0 && scope.stopped.is_none() {
                // The outermost comes last, and its stop reaches those inside it.
                due = scope.put_off.map(|cause| (id, cause)).or(due);
            }
        });
        if let Some((id, cause)) = due {
            self.stop(id, cause, false, after);
        }
        true
    }

    /// Do `each` to scope `id` and those around it but the root, the innermost first.
    fn around(&mut self, id: ScopeId, mut each: impl FnMut(ScopeId, &mut Scope)) {
        let mut at = id;
        while at != ROOT {
            let scope = self.get(at);
            each(at, scope);
            at = scope.parent.unwrap_or(ROOT);
        }
    }

    /// Cancel the tokens of every scope that is stopped, and add the sub-agents under those to
    /// `below`.
    pub(super) fn pass_on(&self, below: &mut Vec<Arc<Driver>>, after: &mut After) {
        for scope in self.open.values().filter(|scope| scope.stopped.is_some()) {
            after.cancel_tokens(scope.stop.clone());
            below.extend(scope.agents.iter().cloned());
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

    /// See [`Inner::leave`].
    fn leave(&mut self, id: ScopeId, after: &mut After) {
        self.finished(id, after);
        self.stop(id, Cause::Cancelled, false, after);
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

/// A scope an agent is about to be spawned under. It does not keep the scope from closing.
pub(crate) struct Under {
    driver: Arc<Driver>,
    scope: ScopeId,
    stop: Arc<Stop>,
}

impl Under {
    /// The agent whose scope it is.
    pub(crate) fn driver(&self) -> &Arc<Driver> {
        &self.driver
    }

    /// Fires when the scope stops.
    pub(crate) fn stopped(&self) -> Arc<Stop> {
        self.stop.clone()
    }
}

/// Something under a scope that has not ended: a sub-agent or an invoked tool call. The scope
/// closes only once this is dropped.
pub(crate) struct Held(Option<Hold>);

struct Hold {
    driver: Arc<Driver>,
    scope: ScopeId,
    /// The sub-agent, by its inbox.
    agent: Option<Uuid>,
}

impl Held {
    pub(crate) fn release(mut self, after: &mut After) {
        if let Some(hold) = self.0.take() {
            hold.release(after);
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(hold) = self.0.take() {
            let mut after = After::default();
            hold.release(&mut after);
            after.run();
        }
    }
}

impl Hold {
    fn release(self, after: &mut After) {
        {
            let mut inner = self.driver.inner.lock();
            // First, since a stop from above came before this end.
            inner.hear(after);
            if let Some(agent) = self.agent {
                let agents = &mut inner.scopes.get(self.scope).agents;
                if let Some(at) = agents.iter().position(|other| other.inbox == agent) {
                    after.release(agents.swap_remove(at));
                }
            }
            inner.scopes.release(self.scope, after);
            inner.lost_calls_ended();
            inner.children_closed();
            inner.settle(after);
        }
        after.release(self.driver);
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
        self.driver.with(|inner, after| {
            // First, since what stopped the agent is what stops the scope then.
            inner.hear(after);
            inner.scopes.finished(self.id, after);
            inner.scopes.stop(self.id, Cause::Cancelled, false, after);
        });
        poll_fn(|cx| {
            let waker = cx.waker().clone();
            self.driver.with(|inner, after| {
                let scope = inner.scopes.get(self.id);
                if scope.held == 0 {
                    after.release_waker(Some(waker));
                    return Poll::Ready(());
                }
                after.release_waker(scope.closer.replace(waker));
                Poll::Pending
            })
        })
        .await;
    }
}

impl Drop for CallScope {
    fn drop(&mut self) {
        self.driver.with(|inner, after| inner.leave(self.id, after));
    }
}

/// An inbox claimed for the agent about to be launched there. Dropping it leaves the inbox as it
/// was if the launch failed.
struct Claim<'a>(&'a Driver);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.inner.lock();
        if inner.state.phase() == Phase::New {
            inner.claimed = false;
            self.0.told.forget();
        }
    }
}

impl Inner {
    /// Stop scope `id`, whose guard is gone, and forget it once it is empty.
    pub(super) fn leave(&mut self, id: ScopeId, after: &mut After) {
        // First, since what stopped the agent is what stops the scope then.
        self.hear(after);
        self.scopes.leave(id, after);
    }

    /// Fails with what stopped `scope`, if it is stopped.
    pub(super) fn check_open(&mut self, scope: ScopeId, after: &mut After) -> Result<(), Cause> {
        self.hear(after);
        match self.scopes.stopped(scope) {
            // A forgotten scope does not know that a shutdown ended the agent it was in.
            Some(cause) => Err(self.state.stop().unwrap_or(cause)),
            None => Ok(()),
        }
    }
}

impl Driver {
    /// Name `scope` as the one an agent is to be spawned under. Fails with what stopped it if it is
    /// stopped.
    pub(crate) fn under(self: &Arc<Self>, scope: ScopeId) -> Result<Under, Cause> {
        self.with(|inner, after| {
            inner.check_open(scope, after)?;
            let stop = inner.scopes.stop_of(scope);
            Ok(Under { driver: self.clone(), scope, stop })
        })
    }

    /// Keep `scope` from closing for a tool call. Fails with what stopped it if it is stopped.
    pub(crate) fn hold(self: &Arc<Self>, scope: ScopeId) -> Result<Held, Cause> {
        self.with(|inner, after| {
            inner.check_open(scope, after)?;
            inner.scopes.hold(scope);
            Ok(Held(Some(Hold { driver: self.clone(), scope, agent: None })))
        })
    }

    /// The call of `scope` must finish. Fails with what stopped it if it is stopped, or is to be.
    pub(crate) fn must_finish(&self, scope: ScopeId) -> Result<(), Cause> {
        self.with(|inner, after| {
            inner.check_open(scope, after)?;
            inner.scopes.must_finish(scope).then_some(()).ok_or(Cause::Cancelled)
        })
    }

    /// The call of `scope` may be stopped again. Returns whether it had to finish.
    pub(crate) fn may_stop(&self, scope: ScopeId) -> bool {
        self.with(|inner, after| {
            inner.hear(after);
            inner.scopes.finished(scope, after)
        })
    }

    /// Put `agent`, which is claimed, under `scope`. A stop of the scope reaches it from now on.
    fn adopt(self: &Arc<Self>, scope: ScopeId, agent: &Arc<Driver>) -> Result<Held, Cause> {
        self.with(|inner, after| {
            inner.check_open(scope, after)?;
            inner.scopes.hold(scope);
            agent.told.under(&self.told);
            inner.scopes.get(scope).agents.push(agent.clone());
            let agent = Some(agent.inbox);
            Ok(Held(Some(Hold { driver: self.clone(), scope, agent })))
        })
    }

    /// Claim the inbox for an agent to be launched by `rt`. Fails if it is taken.
    fn claim(&self, rt: &Arc<RuntimeShared>) -> Result<Claim<'_>, Error> {
        if !Arc::ptr_eq(&self.rt, rt) {
            return Err(Error::InvalidSpawn(format!(
                "inbox {} is reserved in another harness",
                self.id
            )));
        }
        let mut inner = self.inner.lock();
        if inner.claimed {
            return Err(Error::InvalidSpawn(format!(
                "reserved inbox {} already belongs to an agent",
                self.id
            )));
        }
        inner.claimed = true;
        Ok(Claim(self))
    }

    /// Start the agent as `launch` describes, in `rt` and under `under`. What answers the request
    /// is the end of its spawn or resume. A failure here changes nothing: the agent can be started
    /// another time.
    pub(crate) fn launch(
        self: &Arc<Self>,
        rt: &Arc<RuntimeShared>,
        launch: Launch,
        under: Option<Under>,
    ) -> Result<Waiting, Error> {
        // Three steps, each under one agent's lock alone. The inbox is claimed first, so that the
        // parent never takes on an agent that is already another's, or itself.
        let _claim = self.claim(rt)?;
        let held = under.map(|under| under.driver.adopt(under.scope, self));
        self.launch_held(launch, held.transpose().map_err(CancelCause::from)?)
    }

    /// The last step. What `held` keeps open may have been stopped since it was taken.
    fn launch_held(
        self: &Arc<Self>,
        launch: Launch,
        mut held: Option<Held>,
    ) -> Result<Waiting, Error> {
        let op = self.with(|inner, after| {
            if let Some(cause) = self.told.cause() {
                after.release(launch);
                return Err(Error::from(CancelCause::from(cause)));
            }
            let op = inner.launch(launch, after)?;
            inner.held = held.take();
            Ok(op)
        })?;
        Ok(Waiting::new(self.clone(), op))
    }

    /// Open a scope inside `scope`, which something it holds keeps open.
    pub(crate) fn open_scope(self: &Arc<Self>, scope: ScopeId) -> (CallScope, Arc<Stop>) {
        let (id, stop) = self.with(|inner, _| {
            let id = inner.scopes.open(scope);
            (id, inner.scopes.stop_of(id))
        });
        (CallScope::new(self.clone(), id), stop)
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use futures::stream::BoxStream;

    use super::*;
    use crate::AgentId;
    use crate::Cx;
    use crate::Harness;
    use crate::Lifetime;
    use crate::Lineage;
    use crate::Message;
    use crate::ModelParams;
    use crate::ModelRequest;
    use crate::NoopJournal;
    use crate::Policy;
    use crate::Provider;
    use crate::ProviderEvent;
    use crate::Session;
    use crate::driver::Start;
    use crate::event::AgentSpawned;
    use crate::foreign::Guarded;
    use crate::foreign::Shared;
    use crate::middleware::Next;
    use crate::terminal::ContextUpdateTerminal;
    use crate::terminal::ModelCallTerminal;

    struct Nothing;

    #[async_trait]
    impl Policy for Nothing {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "Nothing".into()
        }

        async fn run(&self, _: &mut Session) -> crate::Result<Arc<Message>> {
            unreachable!("it is stopped first")
        }
    }

    impl Provider for Nothing {
        fn model(&self) -> &str {
            "nothing"
        }

        fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
            unreachable!("it is stopped first")
        }
    }

    fn launch(rt: &Arc<RuntimeShared>, child: &Arc<Driver>, cx: &Cx) -> Launch {
        let session = Session::new(
            Cx::for_agent(child, cx.facts()),
            Shared::new(Arc::new(Nothing)),
            ModelParams::default(),
            Next::new(Arc::new([]), Arc::new(ContextUpdateTerminal)),
            Next::new(Arc::new([]), Arc::new(ModelCallTerminal)),
        );
        let spawned = AgentSpawned {
            agent: child.id,
            lineage: Lineage::root(),
            policy: "Nothing".into(),
            name: None,
            resumed: false,
            after: None,
            tool_use: None,
            lifetime: Some(Lifetime::Agent),
        };
        Launch {
            facts: cx.facts().clone(),
            start: Start {
                policy: Shared::new(Arc::new(Nothing)),
                session: Guarded::new(session),
                brought: 0,
            },
            spawned,
            keep_parked: false,
            seed: Vec::new(),
            resumed: None,
            live: rt.reserve_live().0,
            running: rt.track(),
        }
    }

    #[tokio::test]
    async fn the_end_of_what_a_scope_holds_comes_after_a_stop_from_above() {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let held = cx.driver().hold(ROOT).unwrap_or_else(|_| panic!("it runs"));
        cx.driver().told.tell(Cause::ParentFinished, false);
        drop(held);
        assert_eq!(cx.driver().inner.lock().state.stop(), Some(Cause::ParentFinished));
    }

    #[tokio::test]
    async fn a_stop_reaches_a_sub_agent_that_is_not_launched_yet() {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let (rt, cx) = (&harness.shared, Cx::for_test(&harness));
        let child = Driver::new(rt.clone(), AgentId::new());
        let claim = child.claim(rt).unwrap_or_else(|_| panic!("it is free"));
        let held = cx.driver().adopt(ROOT, &child).unwrap_or_else(|_| panic!("it runs"));
        cx.driver().stop(Cause::Cancelled);
        let launched = child.launch_held(launch(rt, &child, &cx), Some(held));
        assert!(matches!(launched, Err(Error::Cancelled)));
        drop(claim);
        assert!(!child.is_started());
        assert!(cx.driver().inner.lock().scopes.is_empty(ROOT), "its parent waits for nothing");
    }
}
