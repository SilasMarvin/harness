//! [`TreeNode`]: a runtime's tree service and the API agents use to link remote children.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;

use futures::TryStreamExt;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::Block;
use harness_core::Cx;
use harness_core::Delivery;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Record;
use harness_core::Result;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::events::ChildLinked;
use crate::layer::TreeLayer;
use crate::protocol::ChildLink;
use crate::protocol::ChildOutcome;
use crate::protocol::Rejected;
use crate::protocol::SpawnChild;
use crate::protocol::SpawnOutcome;
use crate::protocol::SpawnReply;
use crate::service::TreeService;
use crate::service::Unsupported;
use crate::state::CancelProgress;
use crate::state::Link;
use crate::state::State;

/// What a child's service spawns for a [`SpawnChild`] request: the agent and the history it
/// starts from.
pub struct ChildSpec {
    /// The agent to spawn.
    pub agent: Agent,
    /// The child's first messages.
    pub history: Vec<Arc<Message>>,
}

impl ChildSpec {
    /// `agent`, started with a single user message holding `prompt`.
    pub fn prompt(agent: Agent, prompt: impl Into<String>) -> Self {
        Self { agent, history: vec![Arc::new(Message::user(prompt))] }
    }
}

/// Builds the agent for a spawn request from its link and payload. An error refuses the spawn and
/// is reported to the requester.
pub type ChildFactory =
    Arc<dyn Fn(&TreeNode, &ChildLink, Value) -> Result<ChildSpec> + Send + Sync>;

/// How a service retries requests to other services: cancels, and reports that a child finished.
#[derive(Clone, Debug)]
pub struct Retry {
    /// Wait after the first failed attempt.
    pub initial_backoff: Duration,
    /// Longest wait between attempts; each failure doubles the wait up to this.
    pub max_backoff: Duration,
    /// How long one attempt waits for a reply before it counts as failed.
    pub request_timeout: Duration,
    /// Emit [`CancelUndelivered`](crate::CancelUndelivered) after every this many consecutive
    /// failed cancel attempts.
    pub undelivered_after: u32,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(10),
            request_timeout: Duration::from_secs(5),
            undelivered_after: 5,
        }
    }
}

/// Configures a [`TreeNode`].
pub struct TreeConfig {
    service: AgentId,
    journal: Arc<dyn Journal>,
    layer: Arc<TreeLayer>,
    factory: Option<ChildFactory>,
    retry: Retry,
}

impl TreeConfig {
    /// A service with the stable id `service`, reading `journal`, which must be the journal the
    /// runtime writes to. `layer` must be installed on the runtime with
    /// [`layer_spawn`](harness_core::HarnessBuilder::layer_spawn); [`TreeNode::start`] binds it.
    /// Without a [`factory`](Self::factory) the service refuses every spawn request.
    pub fn new(service: AgentId, journal: Arc<dyn Journal>, layer: Arc<TreeLayer>) -> Self {
        Self { service, journal, layer, factory: None, retry: Retry::default() }
    }

    /// Build the agent for each spawn request with `factory`.
    pub fn factory(
        mut self,
        factory: impl Fn(&TreeNode, &ChildLink, Value) -> Result<ChildSpec> + Send + Sync + 'static,
    ) -> Self {
        self.factory = Some(Arc::new(factory));
        self
    }

    /// Replace the default [`Retry`].
    pub fn retry(mut self, retry: Retry) -> Self {
        self.retry = retry;
        self
    }
}

/// A runtime's tree service: a service agent with a stable id that links this runtime's agents to
/// children in other runtimes, spawns children for other runtimes' agents, and carries cancels
/// between them. It never calls a model. Cheap to clone.
///
/// A parent links a child with [`link_child`](Self::link_child) (or
/// [`spawn_remote`](Self::spawn_remote)), which records the link before it is handed out. From then
/// on, a cancel of the parent (not a shutdown) is recorded and delivered to the child's service,
/// retried until that service answers, and survives a restart of either side. A parent that
/// finishes normally leaves its children running; a later cancel of its ancestors still reaches
/// them while this service runs.
///
/// The service processes protocol requests one at a time. It runs until the runtime shuts down,
/// or until recording one of its events fails: then the service agent fails with that error, and
/// every later call fails too.
#[derive(Clone)]
pub struct TreeNode {
    pub(crate) shared: Arc<Shared>,
}

pub(crate) struct Shared {
    pub(crate) service: AgentId,
    pub(crate) harness: Weak<Harness>,
    pub(crate) journal: Arc<dyn Journal>,
    pub(crate) factory: Option<ChildFactory>,
    pub(crate) retry: Retry,
    /// The service agent's context, set when its policy starts.
    pub(crate) cx: OnceLock<Cx>,
    /// Cancelled when the service agent stops.
    pub(crate) stopped: CancellationToken,
    /// Cancelled when recording an event fails; the service agent then fails with `failure`.
    pub(crate) failed: CancellationToken,
    /// Cancelled once recovery has finished; the service answers no request before then.
    pub(crate) recovered: CancellationToken,
    pub(crate) failure: Mutex<Option<Error>>,
    /// What `failure` said, for every call made after it.
    pub(crate) failure_message: OnceLock<String>,
    pub(crate) state: Mutex<State>,
}

impl TreeNode {
    /// Start the tree service of `harness`. If `config`'s journal holds records for the service
    /// id, the service is resumed and its state rebuilt from them; then cancels that were
    /// requested but not acknowledged are sent again, parents whose last run was cancelled (not
    /// shut down) have their linked children cancelled, and finishes of hosted children not yet
    /// acknowledged are reported again.
    ///
    /// The service holds `harness` weakly, to spawn children in it; once the last `Arc` is
    /// dropped, spawn requests are refused.
    ///
    /// Fails with [`Error::DuplicateAgent`] if the service id is already running, and with
    /// [`Error::InvalidSpawn`] if the config's [`TreeLayer`] is bound to another node or is not
    /// installed on `harness`. A failed start stops the service agent and leaves the layer
    /// unbound.
    pub async fn start(harness: &Arc<Harness>, config: TreeConfig) -> Result<Self> {
        let layer = config.layer.clone();
        layer.begin(config.service)?;
        let started = Self::start_claimed(harness, config).await;
        if started.is_err() {
            layer.release();
        }
        started
    }

    async fn start_claimed(harness: &Arc<Harness>, config: TreeConfig) -> Result<Self> {
        let TreeConfig { service, journal, layer, factory, retry } = config;
        let records = load(&*journal, service).await?;
        let shared = Arc::new(Shared {
            service,
            harness: Arc::downgrade(harness),
            journal,
            factory,
            retry,
            cx: OnceLock::new(),
            stopped: CancellationToken::new(),
            failed: CancellationToken::new(),
            recovered: CancellationToken::new(),
            failure: Mutex::new(None),
            failure_message: OnceLock::new(),
            state: Mutex::new(State::replay(&records)),
        });
        let (ready, started) = oneshot::channel();
        let policy = TreeService { shared: shared.clone(), ready: Mutex::new(Some(ready)) };
        let agent = Agent::new(Arc::new(Unsupported), Arc::new(policy));
        let handle = if records.is_empty() {
            let mailbox = harness.reserve(service)?;
            harness.spawn(agent).history(Vec::new()).inbox(mailbox).execute().await?
        } else {
            harness.spawn(agent).resume_from(service).execute().await?
        };
        let ready = if layer.saw_service() {
            started.await.map_err(|_| Error::ShutDown)
        } else {
            Err(Error::InvalidSpawn(
                "the TreeLayer is not installed on this harness; add it with layer_spawn".into(),
            ))
        };
        // Recovery runs before the layer is bound, so no parent resumes while it decides which
        // parents to cancel.
        let recovered = match ready {
            Ok(()) => shared.recover().await,
            Err(e) => Err(e),
        };
        if let Err(e) = recovered {
            handle.cancel();
            let _ = handle.join().await;
            return Err(e);
        }
        shared.recovered.cancel();
        handle.detach();
        layer.bind(&shared);
        Ok(Self { shared })
    }

    /// The service agent's id.
    pub fn service(&self) -> AgentId {
        self.shared.service
    }

    /// Link a new child of the agent `cx` belongs to, to be spawned by `child_service`. Records
    /// [`ChildLinked`] before returning, and watches the parent for a cancel from then on. Hand the
    /// link to [`spawn`](Self::spawn), or send it in a [`SpawnChild`] from elsewhere.
    pub async fn link_child(&self, cx: &Cx, child_service: AgentId) -> Result<ChildLink> {
        let shared = &self.shared;
        shared.check_running()?;
        let parent = cx.agent_id();
        let child = AgentId::new();
        let linked = ChildLinked { agent: shared.service, parent, child, child_service };
        shared.record(linked).await?;
        shared.state.lock().links.insert(
            child,
            Link {
                parent,
                child_service,
                cancel: CancelProgress::None,
                detached: false,
                outcome: None,
            },
        );
        shared.watch(cx);
        Ok(ChildLink {
            child,
            lineage: cx.child_lineage(),
            parent_service: shared.service,
            child_service,
        })
    }

    /// Ask the link's child service to spawn its child with `payload`.
    ///
    /// Spawning is idempotent while the link is open: a repeat returns the same child without
    /// spawning another, so a request that got no answer can be retried. A request that gets no
    /// answer fails with that error and leaves the link open, since the child may be running: a
    /// cancel of the parent still reaches it. Once the link has closed, [`TreeNode::wait`] on
    /// `link.child` reports how the child ended.
    ///
    /// Fails with [`Error::Cancelled`] if the parent was cancelled first (the child's service
    /// refuses it too) and with [`Error::DuplicateAgent`] if the child's id is taken by an agent
    /// this link did not spawn. A refusal for any other reason closes the link and fails with
    /// [`Error::InvalidSpawn`].
    pub async fn spawn(&self, link: &ChildLink, payload: Value) -> Result<RemoteChild> {
        let shared = &self.shared;
        shared.check_running()?;
        {
            let state = shared.state.lock();
            let open =
                state.links.get(&link.child).filter(|_| link.parent_service == shared.service);
            match open {
                None => {
                    return Err(Error::InvalidSpawn(format!(
                        "child {} was not linked by tree service {}",
                        link.child, shared.service
                    )));
                }
                Some(l) if l.cancel != CancelProgress::None => return Err(Error::Cancelled),
                Some(l) if l.detached => {
                    return Err(Error::InvalidSpawn(format!(
                        "the link to {} is closed",
                        link.child
                    )));
                }
                Some(_) => {}
            }
        }
        let request = SpawnChild { link: link.clone(), payload };
        let reply = shared.request(link.child_service, request).await?;
        let refused = match reply_as::<SpawnReply>(&reply) {
            Some(SpawnReply { outcome: SpawnOutcome::Spawned }) => {
                return Ok(RemoteChild { child: link.child, tree: self.clone() });
            }
            Some(SpawnReply { outcome: SpawnOutcome::Cancelled }) => return Err(Error::Cancelled),
            Some(SpawnReply { outcome: SpawnOutcome::Duplicate }) => {
                return Err(Error::DuplicateAgent(link.child));
            }
            Some(SpawnReply { outcome: SpawnOutcome::Failed { reason } }) => reason,
            None => rejection(&reply),
        };
        shared.detach(link.child, ChildOutcome::not_spawned(refused.clone())).await?;
        Err(Error::InvalidSpawn(format!("tree service {} refused: {refused}", link.child_service)))
    }

    /// [`link_child`](Self::link_child), then [`spawn`](Self::spawn).
    pub async fn spawn_remote(
        &self,
        cx: &Cx,
        child_service: AgentId,
        payload: Value,
    ) -> Result<RemoteChild> {
        let link = self.link_child(cx, child_service).await?;
        self.spawn(&link, payload).await
    }

    /// Wait until the link to `child` closes and return how the child ended. Fails with
    /// [`Error::InvalidSpawn`] if this service never linked `child` and with [`Error::ShutDown`]
    /// (or the service's failure) if the service stops first.
    pub async fn wait(&self, child: AgentId) -> Result<ChildOutcome> {
        let shared = &self.shared;
        let rx = {
            let mut state = shared.state.lock();
            match state.links.get(&child) {
                None => {
                    return Err(Error::InvalidSpawn(format!(
                        "child {child} was not linked by tree service {}",
                        shared.service
                    )));
                }
                Some(Link { outcome: Some(outcome), .. }) => return Ok(outcome.clone()),
                Some(_) => {}
            }
            let (tx, rx) = oneshot::channel();
            state.waiters.entry(child).or_default().push(tx);
            rx
        };
        // An outcome that has arrived is returned even if the service has stopped since.
        tokio::select! {
            biased;
            outcome = rx => outcome.map_err(|_| shared.stopped_error()),
            _ = shared.stopped.cancelled() => Err(shared.stopped_error()),
        }
    }

    /// The children of `parent` whose links are open, in the order they were linked.
    pub fn open_children(&self, parent: AgentId) -> Vec<AgentId> {
        let state = self.shared.state.lock();
        state
            .links
            .iter()
            .filter(|(_, l)| l.parent == parent && !l.detached)
            .map(|(child, _)| *child)
            .collect()
    }

    /// The service's state that replaying its journal stream rebuilds, as text. For tests that
    /// compare a running service with [`replayed_state`](Self::replayed_state).
    #[doc(hidden)]
    pub fn durable_state(&self) -> String {
        self.shared.state.lock().durable()
    }

    /// [`durable_state`](Self::durable_state) of a service rebuilt from its journal as it is now.
    #[doc(hidden)]
    pub async fn replayed_state(&self) -> Result<String> {
        let records = self.shared.load(self.shared.service).await?;
        Ok(State::replay(&records).durable())
    }

    /// Resume `child`, which this service spawned before, from the journal, under a scope the
    /// service controls so its parent's cancels reach it again. Like any resume, it goes through
    /// the [`TreeLayer`], so the child's own open links are watched again.
    ///
    /// Fails with [`Error::Cancelled`] if the child's parent cancelled it meanwhile, and with
    /// [`Error::InvalidSpawn`] if this service did not spawn it.
    pub async fn resume_child(&self, child: AgentId, agent: Agent) -> Result<()> {
        self.shared.check_running()?;
        self.shared.resume_child(child, agent).await
    }
}

impl Shared {
    pub(crate) fn cx(&self) -> &Cx {
        self.cx.get().expect("the service's context is set before its TreeNode exists")
    }

    pub(crate) fn node(self: &Arc<Self>) -> TreeNode {
        TreeNode { shared: self.clone() }
    }

    pub(crate) fn harness(&self) -> Result<Arc<Harness>> {
        self.harness.upgrade().ok_or(Error::ShutDown)
    }

    /// Send `block` to the service `to` and wait for its reply, at most
    /// [`Retry::request_timeout`]. No reply in time, or a service `to` that is not running, is
    /// [`Error::Unreachable`]: services keep their ids across restarts, so it may answer later. A
    /// request cut short because this service stopped fails with [`Error::ShutDown`] or the
    /// service's failure.
    pub(crate) async fn request(&self, to: AgentId, block: impl Block) -> Result<Delivery> {
        let cx = self.cx();
        let address = cx.address_of(to);
        let request = cx.request(&address, vec![Box::new(block)]);
        match tokio::time::timeout(self.retry.request_timeout, request).await {
            // The service agent was stopped, not the caller.
            Ok(Err(Error::Cancelled)) => Err(self.stopped_error()),
            Ok(Err(Error::Closed)) if self.stopped.is_cancelled() => Err(self.stopped_error()),
            Ok(Err(Error::UnknownAgent(id))) if id == to => Err(Error::Unreachable(to)),
            Ok(Err(Error::Closed)) => Err(Error::Unreachable(to)),
            Ok(reply) => reply,
            Err(_) => Err(Error::Unreachable(to)),
        }
    }

    /// Journal `event` in the service's stream. A failure fails the service agent, which stops
    /// the node.
    pub(crate) async fn record<E: Event>(&self, event: E) -> Result<()> {
        match self.cx().record(event).await {
            Ok(()) => Ok(()),
            // The service agent has finished, so it was stopped, not failed.
            Err(Error::Closed) => Err(self.stopped_error()),
            Err(e) => Err(self.fail(e)),
        }
    }

    /// Send telemetry `event`. A failure fails the service agent, as for [`record`](Self::record).
    pub(crate) fn emit<E: Event>(&self, event: E) -> Result<()> {
        self.cx().emit(event).map_err(|e| self.fail(e))
    }

    /// Stop the service with `error`, unless it already failed. Returns the error later calls get.
    fn fail(&self, error: Error) -> Error {
        if self.failure_message.set(error.to_string()).is_ok() {
            *self.failure.lock() = Some(error);
            self.failed.cancel();
        }
        self.stopped_error()
    }

    /// The error for a call made after the service stopped: its failure, or [`Error::ShutDown`].
    pub(crate) fn stopped_error(&self) -> Error {
        match self.failure_message.get() {
            Some(failure) => {
                Error::Journal(format!("tree service {} failed: {failure}", self.service))
            }
            None => Error::ShutDown,
        }
    }

    /// Fails once the service has stopped or failed.
    pub(crate) fn check_running(&self) -> Result<()> {
        if self.failed.is_cancelled() || self.stopped.is_cancelled() {
            return Err(self.stopped_error());
        }
        Ok(())
    }

    /// Wait `delay` before the next attempt. `false` if the service stopped meanwhile.
    pub(crate) async fn backoff(&self, delay: &mut Duration) -> bool {
        let wait = *delay;
        *delay = (*delay * 2).min(self.retry.max_backoff);
        tokio::select! {
            biased;
            _ = self.stopped.cancelled() => false,
            _ = tokio::time::sleep(wait) => true,
        }
    }

    async fn recover(self: &Arc<Self>) -> Result<()> {
        self.recover_parents().await?;
        self.recover_children().await
    }

    /// Every journal record of `agent`.
    pub(crate) async fn load(&self, agent: AgentId) -> Result<Vec<Record>> {
        load(&*self.journal, agent).await
    }
}

/// Every journal record of `agent`.
async fn load(journal: &dyn Journal, agent: AgentId) -> Result<Vec<Record>> {
    journal.load(agent).try_collect().await
}

/// The `AgentFinished` ending the agent's latest run; `None` if it has not finished since it was
/// last spawned or resumed.
pub(crate) fn last_finish(records: &[Record]) -> Option<&AgentFinished> {
    let mut finish = None;
    for record in records {
        let event = record.event.as_any();
        if event.is::<AgentSpawned>() {
            finish = None;
        } else if let Some(finished) = event.downcast_ref::<AgentFinished>() {
            finish = Some(finished);
        }
    }
    finish
}

/// The reply's first block, if it is a `T`.
pub(crate) fn reply_as<T: Clone + 'static>(reply: &Delivery) -> Option<T> {
    reply.content().first()?.as_any().downcast_ref::<T>().cloned()
}

/// Why the reply is not the answer that was expected.
pub(crate) fn rejection(reply: &Delivery) -> String {
    match reply_as::<Rejected>(reply) {
        Some(Rejected { reason }) => reason,
        None => "unexpected reply".to_string(),
    }
}

/// A child spawned in another runtime through [`TreeNode::spawn`].
#[derive(Clone)]
pub struct RemoteChild {
    child: AgentId,
    tree: TreeNode,
}

impl RemoteChild {
    /// The child's id.
    pub fn id(&self) -> AgentId {
        self.child
    }

    /// Wait for the child to finish and return how it ended. See [`TreeNode::wait`].
    pub async fn wait(&self) -> Result<ChildOutcome> {
        self.tree.wait(self.child).await
    }
}

impl std::fmt::Debug for RemoteChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteChild").field("child", &self.child).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for TreeNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreeNode").field("service", &self.shared.service).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use harness_testing::MemoryJournal;

    use super::*;
    use crate::events::ChildCancelled;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_record_after_shutdown_is_a_shutdown_not_a_failure() {
        let journal = MemoryJournal::new();
        let layer = TreeLayer::new();
        let harness =
            Harness::builder().journal(journal.clone()).layer_spawn(layer.clone()).build();
        let harness = Arc::new(harness);
        let config = TreeConfig::new(AgentId::new(), journal, layer);
        let node = TreeNode::start(&harness, config).await.unwrap();
        harness.shutdown().await;

        let cancelled =
            ChildCancelled { agent: node.service(), child: AgentId::new(), by: AgentId::new() };
        let err = node.shared.record(cancelled).await.unwrap_err();
        assert!(matches!(err, Error::ShutDown), "got: {err:?}");
        assert!(node.shared.failure_message.get().is_none(), "a shutdown is not latched");
        let err = node.link_child(&Cx::for_test(&harness), AgentId::new()).await.unwrap_err();
        assert!(matches!(err, Error::ShutDown), "got: {err:?}");
    }
}
