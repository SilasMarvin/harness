use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::event::Event;
use crate::id::AgentId;
use crate::middleware::Middleware;
use crate::middleware::Spawn;
use crate::runtime::Agent;
use crate::runtime::AgentHandle;
use crate::runtime::RuntimeShared;

#[derive(Clone)]
pub struct Cx {
    pub(crate) inner: Arc<CxInner>,
}

pub(crate) struct CxInner {
    pub(crate) agent_id: AgentId,
    pub(crate) depth: usize,
    pub(crate) cancel: CancellationToken,
    pub(crate) events: mpsc::UnboundedSender<Arc<dyn Event>>,
    pub(crate) extensions: Extensions,
    pub(crate) rt: Arc<RuntimeShared>,
    pub(crate) turn: Arc<std::sync::atomic::AtomicU32>,
}

impl Cx {
    pub(crate) fn new(
        agent_id: AgentId,
        depth: usize,
        cancel: CancellationToken,
        events: mpsc::UnboundedSender<Arc<dyn Event>>,
        extensions: Extensions,
        rt: Arc<RuntimeShared>,
        turn: Arc<std::sync::atomic::AtomicU32>,
    ) -> Self {
        Self { inner: Arc::new(CxInner { agent_id, depth, cancel, events, extensions, rt, turn }) }
    }

    /// Build a `Cx` for a child agent: inherits the runtime's extensions, merges the
    /// caller-supplied `extras` (callers' overrides win on conflict), and pins the
    /// runtime reference so middleware/tools can find it via
    /// `cx.get::<Arc<RuntimeShared>>()`.
    pub(crate) fn child(
        agent_id: AgentId,
        depth: usize,
        cancel: CancellationToken,
        runtime: Arc<RuntimeShared>,
        extras: Extensions,
    ) -> Self {
        let mut ext = runtime.extensions.inherited();
        for (k, v) in extras.map.iter() {
            Arc::make_mut(&mut ext.map).insert(*k, v.clone());
        }
        // Runtime shared is the structural anchor for middleware lookup and
        // must not be clobbered by caller-supplied overrides.
        ext.insert(runtime.clone());
        let turn = Arc::new(std::sync::atomic::AtomicU32::new(0));
        Self::new(agent_id, depth, cancel, runtime.events.clone(), ext, runtime, turn)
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

    pub fn cancel_token(&self) -> CancellationToken {
        self.inner.cancel.clone()
    }

    pub fn cancel(&self) {
        self.inner.cancel.cancel();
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

    pub async fn spawn(
        &self,
        agent: Agent,
        input: impl Into<String>,
    ) -> crate::error::Result<AgentHandle> {
        let prompt = input.into();
        let seed = vec![Arc::new(crate::content::Message::user(prompt))];
        self.spawn_with_history(agent, seed).await
    }

    /// Spawn an agent with an explicit message history. Useful for callers
    /// that want to inject system/developer messages before the user prompt.
    pub async fn spawn_with_history(
        &self,
        agent: Agent,
        seed: Vec<Arc<crate::content::Message>>,
    ) -> crate::error::Result<AgentHandle> {
        let req = crate::middleware::SpawnReq {
            agent,
            seed,
            labels: Default::default(),
            parent: self.agent_id(),
            depth: self.depth() + 1,
            live_agents: self.inner.rt.live_agents.load(std::sync::atomic::Ordering::SeqCst),
        };
        let chain: Arc<[Arc<dyn Middleware<Spawn>>]> = self.inner.rt.spawn_mw.clone();
        let terminal: Arc<dyn crate::middleware::Terminal<Spawn>> =
            self.inner.rt.spawn_terminal.clone();
        let next = crate::middleware::Next::new(chain, terminal);
        next.run(req, self.clone()).await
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

    pub fn with<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.insert(value);
        self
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
