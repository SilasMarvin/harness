use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cancel::CancelToken;
use crate::error::CancelReason;
use crate::event::Event;
use crate::id::AgentId;
use crate::mailbox::Inbox;
use crate::mailbox::InboxListener;
use crate::runtime::Agent;
use crate::runtime::RuntimeShared;

#[derive(Clone)]
pub struct Cx {
    pub(crate) inner: Arc<CxInner>,
}

pub(crate) struct CxInner {
    pub(crate) agent_id: AgentId,
    pub(crate) depth: usize,
    pub(crate) cancel: CancelToken,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    pub(crate) extensions: Extensions,
    pub(crate) rt: Arc<RuntimeShared>,
    pub(crate) turn: Arc<std::sync::atomic::AtomicU32>,
    pub(crate) inbox: Inbox,
}

impl Cx {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        agent_id: AgentId,
        depth: usize,
        cancel: CancelToken,
        events: mpsc::UnboundedSender<Arc<dyn Event>>,
        extensions: Extensions,
        rt: Arc<RuntimeShared>,
        turn: Arc<std::sync::atomic::AtomicU32>,
        inbox: Inbox,
    ) -> Self {
        Self {
            inner: Arc::new(CxInner {
                agent_id,
                depth,
                cancel,
                events,
                extensions,
                rt,
                turn,
                inbox,
            }),
        }
    }

    /// Build a `Cx` for a child agent: inherits the runtime's extensions, merges the
    /// caller-supplied `extras` (callers' overrides win on conflict), and pins the
    /// runtime reference so middleware/tools can find it via
    /// `cx.get::<Arc<RuntimeShared>>()`.
    pub(crate) fn child(
        agent_id: AgentId,
        depth: usize,
        cancel: CancelToken,
        runtime: Arc<RuntimeShared>,
        extras: Extensions,
        inbox: Inbox,
    ) -> Self {
        let mut ext = runtime.extensions.inherited();
        for (k, v) in extras.map.iter() {
            Arc::make_mut(&mut ext.map).insert(*k, v.clone());
        }
        // Runtime shared is the structural anchor for middleware lookup and
        // must not be clobbered by caller-supplied overrides.
        ext.insert(runtime.clone());
        let turn = Arc::new(std::sync::atomic::AtomicU32::new(0));
        Self::new(agent_id, depth, cancel, runtime.events.clone(), ext, runtime, turn, inbox)
    }

    pub fn agent_id(&self) -> AgentId {
        self.inner.agent_id
    }

    pub fn depth(&self) -> usize {
        self.inner.depth
    }

    pub fn turn(&self) -> u32 {
        self.inner.turn.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the raw `CancellationToken` for callers that only
    /// need a future or a "is cancelled" signal. The returned token
    /// shares the inner cascade with the typed [`CancelToken`], so
    /// cancelling via either path observes the same signal.
    pub fn cancel_token(&self) -> CancellationToken {
        self.inner.cancel.as_inner().clone()
    }

    /// Returns the [`CancelReason`] this token was cancelled for, if
    /// any. Defaults to [`CancelReason::UserRequested`] when the
    /// token was cancelled through a path that did not stamp a
    /// reason (e.g. `Harness::shutdown`).
    pub fn cancel_reason(&self) -> CancelReason {
        self.inner.cancel.reason()
    }

    pub fn cancel(&self) {
        self.inner.cancel.cancel();
    }

    /// Get a cloneable, read-only handle to the inbox. Tools can use
    /// this to peek at what's queued or wait for new arrivals.
    /// Every Cx has an inbox (the root Cx's is closed at creation).
    pub fn inbox(&self) -> InboxListener {
        self.inner.inbox.listener()
    }

    pub fn emit<E: Event>(&self, event: E) {
        let _ = self.inner.events.send(Arc::new(event));
    }

    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner.extensions.get::<T>()
    }

    pub fn extensions(&self) -> &Extensions {
        &self.inner.extensions
    }

    /// Begin spawning a sub-agent with the given [`Seed`](crate::spawn::Seed).
    /// The seed is required at this entry point; chain
    /// `.inbox(mailbox)` to supply a caller-built mailbox before
    /// `.execute()`. The spawned agent has this `Cx`'s agent as
    /// its `parent`. `Seed::Resume` is not supported here — only
    /// `Harness::spawn` can replay a journal.
    pub fn spawn(&self, agent: Agent, seed: crate::spawn::Seed) -> crate::spawn::Spawn<'_, Self> {
        crate::spawn::Spawn::new(self, agent, seed)
    }

    /// Build a `Cx` for testing a `Tool` outside an agent. The
    /// returned `Cx` belongs to a "test agent" that never runs —
    /// it has a real `AgentId`, a real open inbox, a real cancel
    /// token, and the runtime's extensions, but no session or
    /// policy. Use this in tests that need to call
    /// `Tool::call(input, cx)` without going through an agent.
    ///
    /// Sub-agents spawned from this `Cx` will have the test
    /// agent's `AgentId` as their `parent`. The test agent itself
    /// does not appear in the event log unless a tool emits events
    /// on its behalf.
    pub fn for_test(harness: &crate::runtime::Harness, inbox: Inbox) -> Self {
        let shared = harness.shared.clone();
        Self::child(
            AgentId::alloc(),
            0,
            shared.cancel_root.clone(),
            shared,
            crate::context::Extensions::new(),
            inbox,
        )
    }
}

#[derive(Default, Clone)]
pub struct Extensions {
    map: Arc<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Extensions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) {
        let map = Arc::make_mut(&mut self.map);
        map.insert(TypeId::of::<T>(), Arc::new(value));
    }

    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.map.get(&TypeId::of::<T>()).and_then(|v| v.downcast_ref::<T>())
    }

    pub fn inherited(&self) -> Extensions {
        Extensions { map: self.map.clone() }
    }
}

impl std::fmt::Debug for Extensions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Extensions").field("entries", &self.map.len()).finish()
    }
}

impl std::fmt::Debug for Cx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cx")
            .field("agent_id", &self.inner.agent_id)
            .field("depth", &self.inner.depth)
            .field("turn", &self.turn())
            .finish()
    }
}
