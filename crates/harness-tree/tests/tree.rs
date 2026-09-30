//! Agent trees across simulated runtimes: one harness, journal, and tree service per `Network`
//! node, sharing nothing but the network. Every protocol message crosses as JSON.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Router;
use harness_core::Session;
use harness_core::Signal;
use harness_policies::Chat;
use harness_testing::MemoryJournal;
use harness_testing::Network;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::text_of;
use harness_tree::CancelAcked;
use harness_tree::CancelRequested;
use harness_tree::CancelUndelivered;
use harness_tree::ChildCancelled;
use harness_tree::ChildDetached;
use harness_tree::ChildLink;
use harness_tree::ChildNotSpawned;
use harness_tree::ChildReturned;
use harness_tree::ChildSpawned;
use harness_tree::ChildSpec;
use harness_tree::RemoteTask;
use harness_tree::Retry;
use harness_tree::TreeConfig;
use harness_tree::TreeLayer;
use harness_tree::TreeNode;
use harness_tree::protocol::CancelChild;
use harness_tree::protocol::Rejected;
use harness_tree::protocol::SpawnChild;
use harness_tree::protocol::SpawnOutcome;
use harness_tree::protocol::SpawnReply;
use serde_json::Value;
use serde_json::json;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const BOUND: Duration = Duration::from_secs(5);

type Events = broadcast::Receiver<Arc<dyn Event>>;

/// One simulated runtime with its tree service.
struct Node {
    harness: Arc<Harness>,
    router: Arc<dyn Router>,
    journal: Arc<MemoryJournal>,
    tree: TreeNode,
}

impl Node {
    async fn start(network: &Arc<Network>, service: AgentId) -> Self {
        Self::restart(network, service, MemoryJournal::new()).await
    }

    /// A runtime on a new node, starting the tree service `service` from `journal`.
    async fn restart(
        network: &Arc<Network>,
        service: AgentId,
        journal: Arc<MemoryJournal>,
    ) -> Self {
        Self::restart_through(network, service, journal.clone(), journal).await
    }

    /// [`restart`](Self::restart), reading and writing `memory` through `journal`.
    async fn restart_through(
        network: &Arc<Network>,
        service: AgentId,
        memory: Arc<MemoryJournal>,
        journal: Arc<dyn Journal>,
    ) -> Self {
        let router = network.node();
        let layer = TreeLayer::new();
        let harness = Harness::builder()
            .router(router.clone())
            .journal(journal.clone())
            .layer_spawn(layer.clone())
            .build();
        let harness = Arc::new(harness);
        let config = TreeConfig::new(service, journal, layer).factory(factory).retry(fast());
        let tree = TreeNode::start(&harness, config).await.unwrap();
        Self { harness, router, journal: memory, tree }
    }

    fn service(&self) -> AgentId {
        self.tree.service()
    }

    fn count<E: Event>(&self, agent: AgentId) -> usize {
        self.journal.events_of(agent).iter().filter(|e| e.as_any().is::<E>()).count()
    }

    fn finish_cause(&self, agent: AgentId) -> Option<Option<CancelCause>> {
        self.journal
            .events_of(agent)
            .iter()
            .find_map(|e| e.as_any().downcast_ref::<AgentFinished>().map(|f| f.cancel_cause))
    }
}

fn fast() -> Retry {
    Retry {
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(50),
        request_timeout: Duration::from_millis(300),
        undelivered_after: 2,
    }
}

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(policy))
}

/// Builds children from the test payloads: `await_cancel`, `reply` with `text`, and `delegate`
/// to the service `to`. A payload without a kind is a `remote_task` prompt, answered by a chat
/// agent.
fn factory(tree: &TreeNode, _link: &ChildLink, payload: Value) -> Result<ChildSpec> {
    let spec = match payload["kind"].as_str() {
        Some("await_cancel") => ChildSpec::prompt(agent(AwaitCancel), ""),
        Some("reply") => {
            let text = payload["text"].as_str().unwrap_or_default().to_string();
            ChildSpec::prompt(agent(Reply(text)), "")
        }
        Some("delegate") => {
            let to = serde_json::from_value(payload["to"].clone())?;
            ChildSpec::prompt(agent(Delegate { tree: tree.clone(), to }), "")
        }
        Some("link_and_return") => {
            let to = serde_json::from_value(payload["to"].clone())?;
            let child = payload["child"].clone();
            ChildSpec::prompt(agent(ReturnAfterLinking { tree: tree.clone(), to, child }), "")
        }
        Some("await_signal") => ChildSpec::prompt(agent(AwaitSignal), ""),
        _ => {
            let prompt = RemoteTask::prompt_of(&payload)?;
            let provider = ScriptedProvider::new(vec![Step::text(format!("remote: {prompt}"))]);
            ChildSpec::prompt(Agent::new(provider, Arc::new(Chat)), prompt)
        }
    };
    Ok(spec)
}

fn await_cancel() -> Value {
    json!({"kind": "await_cancel"})
}

/// Spawns a `child` through `to`, then returns at once.
struct ReturnAfterLinking {
    tree: TreeNode,
    to: AgentId,
    child: Value,
}

#[async_trait]
impl Policy for ReturnAfterLinking {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        self.tree.spawn_remote(session.cx(), self.to, self.child.clone()).await?;
        Ok(Arc::new(Message::assistant("linked")))
    }
}

/// Returns `interrupted` once interrupted.
struct AwaitSignal;

#[async_trait]
impl Policy for AwaitSignal {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        while let Signal::Deliver(_) = session.next_signal().await? {}
        Ok(Arc::new(Message::assistant("interrupted")))
    }
}

/// Waits for its token, then fails with `Cancelled`.
struct AwaitCancel;

#[async_trait]
impl Policy for AwaitCancel {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

/// Returns its text at once.
struct Reply(String);

#[async_trait]
impl Policy for Reply {
    async fn run(&self, _session: Session) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::assistant(self.0.clone())))
    }
}

/// Spawns an `await_cancel` child through `to`, then waits for its own token.
struct Delegate {
    tree: TreeNode,
    to: AgentId,
}

#[async_trait]
impl Policy for Delegate {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        self.tree.spawn_remote(cx, self.to, await_cancel()).await?;
        cx.cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

/// The first event of type `E` on `rx` that `pick` maps to `Some`.
async fn next<E: Event, T>(rx: &mut Events, pick: impl Fn(&E) -> Option<T>) -> T {
    let wait = async {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    if let Some(found) = event.as_any().downcast_ref::<E>().and_then(&pick) {
                        return found;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("the event bus closed"),
            }
        }
    };
    tokio::time::timeout(BOUND, wait).await.expect("timed out waiting for an event")
}

/// The cancel cause `agent`'s `AgentFinished` reports on `rx`.
async fn finished(rx: &mut Events, agent: AgentId) -> Option<CancelCause> {
    next::<AgentFinished, _>(rx, |f| (f.agent == agent).then_some(f.cancel_cause)).await
}

fn crossed(network: &Network, tag: &str) -> usize {
    network.frames().iter().filter(|f| f.contains(tag)).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_task_returns_the_remote_agents_reply() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let provider = ScriptedProvider::new(vec![
        Step::tool_call("t1", "remote_task", json!({"prompt": "hello"})),
        Step::text("parent done"),
    ]);
    let tool = Arc::new(RemoteTask::new(a.tree.clone(), b.service()));
    let parent = Agent::new(provider.clone(), Arc::new(Chat)).tool(tool);

    let handle = a.harness.spawn(parent).prompt("go").execute().await.unwrap();
    let parent_id = handle.id();
    let out = tokio::time::timeout(BOUND, handle.join()).await.unwrap().unwrap();
    assert_eq!(out.text(), "parent done");

    let result = &provider.requests()[1].messages[2];
    let tool_result = result.content[0].as_any().downcast_ref::<harness_core::ToolResult>();
    let tool_result = tool_result.expect("the second request answers the tool use");
    assert!(!tool_result.is_error, "{tool_result:?}");
    assert_eq!(text_of(&tool_result.content), "remote: hello");
    assert_eq!(a.count::<ChildDetached>(a.service()), 1);
    assert!(a.tree.open_children(parent_id).is_empty());
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_parent_cancels_the_remote_child() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, b.service(), await_cancel()).await.unwrap();
    assert_eq!(a.tree.open_children(parent.agent_id()), vec![child.id()]);

    parent.cancel();
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    assert_eq!(outcome.error.as_deref(), Some("cancelled"));
    assert_eq!(b.finish_cause(child.id()), Some(Some(CancelCause::Cancelled)));
    assert_eq!(a.count::<CancelRequested>(a.service()), 1);
    assert_eq!(a.count::<CancelAcked>(a.service()), 1);
    assert_eq!(b.count::<ChildCancelled>(b.service()), 1);
    assert!(a.tree.open_children(parent.agent_id()).is_empty());
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_cascades_across_three_runtimes() {
    let network = Network::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, AgentId::new()).await;
    let c = Node::start(&network, AgentId::new()).await;
    let mut c_events = c.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let payload = json!({"kind": "delegate", "to": c.service()});
    let middle = a.tree.spawn_remote(&parent, b.service(), payload).await.unwrap();
    let leaf = next::<ChildSpawned, _>(&mut c_events, |s| Some(s.child)).await;

    parent.cancel();
    assert_eq!(finished(&mut c_events, leaf).await, Some(CancelCause::Cancelled));
    let outcome = tokio::time::timeout(BOUND, middle.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));

    let lineage = c
        .journal
        .events_of(leaf)
        .iter()
        .find_map(|e| e.as_any().downcast_ref::<AgentSpawned>().map(|s| s.lineage.clone()))
        .unwrap();
    assert_eq!(lineage.ancestors(), &[middle.id(), parent.agent_id()]);
    for node in [a, b, c] {
        node.harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutting_down_the_parents_runtime_does_not_cancel_its_remote_children() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, b.service(), await_cancel()).await.unwrap();

    a.harness.shutdown().await;
    assert_eq!(parent.cancel_cause(), Some(CancelCause::ShutDown));
    // A cancel is recorded before it is sent, and a stopped service records nothing more, so
    // none was sent and none ever will be.
    assert_eq!(a.count::<CancelRequested>(a.service()), 0);
    assert_eq!(crossed(&network, "harness_tree_cancel_child"), 0);
    assert_eq!(b.finish_cause(child.id()), None, "the child is still running");
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_before_the_spawn_refuses_it() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let mut a_events = a.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let link = a.tree.link_child(&parent, b.service()).await.unwrap();

    parent.cancel();
    let outcome = next::<ChildDetached, _>(&mut a_events, |d| Some(d.outcome.clone())).await;
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    let err = a.tree.spawn(&link, await_cancel()).await.unwrap_err();
    assert!(matches!(err, Error::Cancelled), "got: {err:?}");

    // The child's service refuses the link too, whoever sends it.
    let sender = Cx::for_test(&a.harness);
    let request = SpawnChild { link: link.clone(), payload: await_cancel() };
    let reply = sender.request(&sender.address_of(b.service()), vec![Box::new(request)]).await;
    let reply = reply.unwrap();
    let reply = reply.content()[0].as_any().downcast_ref::<SpawnReply>().unwrap();
    assert_eq!(reply.outcome, SpawnOutcome::Cancelled);
    assert!(b.journal.events_of(link.child).is_empty(), "nothing was spawned");
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_spawns_at_most_one_child_and_a_retry_returns_it() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let parent = Cx::for_test(&a.harness);
    let link = a.tree.link_child(&parent, b.service()).await.unwrap();
    let child = a.tree.spawn(&link, await_cancel()).await.unwrap();

    let retried = a.tree.spawn(&link, await_cancel()).await.unwrap();
    assert_eq!(retried.id(), link.child, "a retry answers with the child already spawned");
    let sender = Cx::for_test(&a.harness);
    let foreign = ChildLink { parent_service: AgentId::new(), ..link.clone() };
    let request = SpawnChild { link: foreign, payload: await_cancel() };
    let reply = sender.request(&sender.address_of(b.service()), vec![Box::new(request)]).await;
    let reply = reply.unwrap();
    let reply = reply.content()[0].as_any().downcast_ref::<SpawnReply>().unwrap();
    assert_eq!(reply.outcome, SpawnOutcome::Duplicate, "another owner cannot claim the child");
    assert_eq!(b.count::<AgentSpawned>(link.child), 1);

    parent.cancel();
    tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    let err = a.tree.spawn(&link, await_cancel()).await.unwrap_err();
    assert!(matches!(err, Error::Cancelled), "got: {err:?}");
    assert_eq!(b.count::<AgentSpawned>(link.child), 1);
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_a_partition_lands_after_it_heals() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let mut a_events = a.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, b.service(), await_cancel()).await.unwrap();

    network.partition(&b.router);
    parent.cancel();
    let undelivered = next::<CancelUndelivered, _>(&mut a_events, |u| Some(u.attempts)).await;
    assert!(undelivered >= 2);
    assert_eq!(b.finish_cause(child.id()), None, "the child is still running");

    network.heal(&b.router);
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_parent_service_delivers_a_pending_cancel() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, service).await;
    let b = Node::start(&network, AgentId::new()).await;
    let mut a_events = a.harness.subscribe();
    let mut b_events = b.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, b.service(), await_cancel()).await.unwrap();

    network.partition(&a.router);
    parent.cancel();
    next::<CancelRequested, _>(&mut a_events, |_| Some(())).await;
    a.harness.shutdown().await;
    assert_eq!(b.finish_cause(child.id()), None, "the cancel was not delivered");

    let restarted = Node::restart(&network, service, a.journal.clone()).await;
    assert_eq!(finished(&mut b_events, child.id()).await, Some(CancelCause::Cancelled));
    let outcome = tokio::time::timeout(BOUND, restarted.tree.wait(child.id())).await.unwrap();
    assert_eq!(outcome.unwrap().cancel_cause, Some(CancelCause::Cancelled));
    restarted.harness.shutdown().await;
    b.harness.shutdown().await;
}

/// Links an `await_cancel` child through `to`, then waits for its own token.
struct LinkThenWait {
    tree: TreeNode,
    to: AgentId,
}

#[async_trait]
impl Policy for LinkThenWait {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        self.tree.spawn_remote(cx, self.to, await_cancel()).await?;
        cx.cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_parent_is_watched_again() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, service).await;
    let b = Node::start(&network, AgentId::new()).await;
    let mut b_events = b.harness.subscribe();
    let policy = LinkThenWait { tree: a.tree.clone(), to: b.service() };
    let handle = a.harness.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let parent = handle.id();
    let child = next::<ChildSpawned, _>(&mut b_events, |s| Some(s.child)).await;

    a.harness.shutdown().await;
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));
    let restarted = Node::restart(&network, service, a.journal.clone()).await;
    assert_eq!(restarted.tree.open_children(parent), vec![child]);
    // Recovery decides before `start` returns, so a cancel would be recorded by now.
    let cancels = restarted.count::<CancelRequested>(service);
    assert_eq!(cancels, 0, "a shut-down parent does not cancel its children");

    // Only the runtime's TreeLayer re-arms the watcher: the resumed agent is built as usual.
    let resumed = restarted.harness.spawn(agent(AwaitCancel)).resume_from(parent).execute();
    let resumed = resumed.await.unwrap();
    resumed.cancel();
    assert_eq!(finished(&mut b_events, child).await, Some(CancelCause::Cancelled));
    restarted.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_from_a_service_that_does_not_own_the_link_is_rejected() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let other = Node::start(&network, AgentId::new()).await;
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, b.service(), await_cancel()).await.unwrap();

    let intruder = Cx::for_test(&other.harness);
    let cancel = vec![Box::new(CancelChild { child: child.id() }) as _];
    let reply = intruder.request(&intruder.address_of(b.service()), cancel).await.unwrap();
    let rejected = reply.content()[0].as_any().downcast_ref::<Rejected>();
    assert!(rejected.is_some(), "got: {:?}", reply.content());
    assert_eq!(b.count::<ChildCancelled>(b.service()), 0);
    assert_eq!(b.finish_cause(child.id()), None, "the child is still running");

    parent.cancel();
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled), "the owner still can");
    for node in [a, b, other] {
        node.harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_that_finishes_detaches_its_link() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let parent = Cx::for_test(&a.harness);
    let payload = json!({"kind": "reply", "text": "hi"});
    let child = a.tree.spawn_remote(&parent, b.service(), payload).await.unwrap();

    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.message.unwrap().text(), "hi");
    assert_eq!((outcome.error, outcome.cancel_cause), (None, None));
    assert_eq!(a.count::<ChildDetached>(a.service()), 1);
    assert!(a.tree.open_children(parent.agent_id()).is_empty(), "nothing is left to cancel");
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_cancelled_while_its_runtime_is_down_is_refused_on_resume() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, service).await;
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, service, await_cancel()).await.unwrap();

    b.harness.shutdown().await;
    assert_eq!(b.finish_cause(child.id()), Some(Some(CancelCause::ShutDown)));
    let mut a_events = a.harness.subscribe();
    parent.cancel();
    next::<CancelUndelivered, _>(&mut a_events, |_| Some(())).await;

    let restarted = Node::restart(&network, service, b.journal.clone()).await;
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    let err = restarted.tree.resume_child(child.id(), agent(AwaitCancel)).await.unwrap_err();
    assert!(matches!(err, Error::Cancelled), "got: {err:?}");
    a.harness.shutdown().await;
    restarted.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_resumed_after_its_runtime_restarts_is_cancelled_with_its_parent() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, service).await;
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, service, await_cancel()).await.unwrap();
    b.harness.shutdown().await;

    let restarted = Node::restart(&network, service, b.journal.clone()).await;
    let mut b_events = restarted.harness.subscribe();
    restarted.tree.resume_child(child.id(), agent(AwaitCancel)).await.unwrap();
    parent.cancel();
    assert_eq!(finished(&mut b_events, child.id()).await, Some(CancelCause::Cancelled));
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    a.harness.shutdown().await;
    restarted.harness.shutdown().await;
}

/// Links a `reply` child through `to`, waits for it, and returns.
struct LinkAndReturn {
    tree: TreeNode,
    to: AgentId,
}

#[async_trait]
impl Policy for LinkAndReturn {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        self.tree.spawn_remote(session.cx(), self.to, await_cancel()).await?;
        Ok(Arc::new(Message::assistant("linked")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parent_resumed_in_the_same_runtime_is_watched_through_its_new_run() {
    let network = Network::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, AgentId::new()).await;
    let mut b_events = b.harness.subscribe();
    let policy = LinkAndReturn { tree: a.tree.clone(), to: b.service() };
    let first = a.harness.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let parent = first.id();
    first.join().await.unwrap();
    let child = next::<ChildSpawned, _>(&mut b_events, |s| Some(s.child)).await;
    assert_eq!(a.tree.open_children(parent), vec![child], "a finished parent keeps its children");

    let resumed = a.harness.spawn(agent(AwaitCancel)).resume_from(parent).execute();
    let resumed = resumed.await.unwrap();
    resumed.cancel();
    assert_eq!(finished(&mut b_events, child).await, Some(CancelCause::Cancelled));
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tree_layer_must_be_installed_and_bound() {
    let network = Network::new();
    let journal = MemoryJournal::new();
    let harness =
        Arc::new(Harness::builder().router(network.node()).journal(journal.clone()).build());
    let config = TreeConfig::new(AgentId::new(), journal.clone(), TreeLayer::new());
    let err = TreeNode::start(&harness, config).await.unwrap_err();
    assert!(matches!(err, Error::InvalidSpawn(ref m) if m.contains("not installed")), "{err:?}");
    harness.shutdown().await;

    let layer = TreeLayer::new();
    let harness = Harness::builder()
        .router(network.node())
        .journal(journal.clone())
        .layer_spawn(layer.clone())
        .build();
    let first = harness.spawn(agent(Reply("done".into()))).prompt("").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();
    let result = harness.spawn(agent(AwaitCancel)).resume_from(id).execute().await;
    let Err(err) = result else { panic!("an unbound layer must refuse resumes") };
    assert!(matches!(err, Error::InvalidSpawn(ref m) if m.contains("not bound")), "{err:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_journal_write_stops_the_service_loudly() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, b.service(), await_cancel()).await.unwrap();

    a.journal.fail_after(0);
    parent.cancel();
    let err = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap_err();
    assert!(matches!(err, Error::Journal(ref m) if m.contains("injected failure")), "{err:?}");
    let err = a.tree.link_child(&Cx::for_test(&a.harness), b.service()).await.unwrap_err();
    assert!(matches!(err, Error::Journal(_)), "later calls fail too: {err:?}");
    assert_eq!(
        crossed(&network, "harness_tree_cancel_child"),
        0,
        "an unrecorded cancel is not sent"
    );
    assert_eq!(b.finish_cause(child.id()), None);
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_linked_to_its_parents_own_runtime_spawns_and_is_cancelled() {
    let network = Network::new();
    let a = Node::start(&network, AgentId::new()).await;
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, a.service(), await_cancel()).await.unwrap();

    parent.cancel();
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    a.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_to_a_stopped_service_is_unreachable_until_it_restarts() {
    let network = Network::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, AgentId::new()).await;
    let parent = Cx::for_test(&a.harness);
    let link = a.tree.link_child(&parent, b.service()).await.unwrap();

    b.journal.fail_after(0);
    let err = a.tree.spawn(&link, await_cancel()).await.unwrap_err();
    assert!(matches!(err, Error::Unreachable(id) if id == b.service()), "no reply: {err:?}");
    let err = a.tree.spawn(&link, await_cancel()).await.unwrap_err();
    assert!(matches!(err, Error::Unreachable(id) if id == b.service()), "stopped: {err:?}");

    b.harness.shutdown().await;
    b.journal.fail_after(usize::MAX);
    let b = Node::restart(&network, b.service(), b.journal.clone()).await;
    let child = a.tree.spawn(&link, await_cancel()).await.unwrap();
    parent.cancel();
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

/// A [`MemoryJournal`] whose loads of one agent wait until `open` is cancelled.
struct HeldLoads {
    inner: Arc<MemoryJournal>,
    held: AgentId,
    reached: Arc<tokio::sync::Notify>,
    open: CancellationToken,
}

#[async_trait]
impl Journal for HeldLoads {
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<()> {
        self.inner.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        if agent != self.held {
            return self.inner.load(agent);
        }
        let (inner, reached, open) = (self.inner.clone(), self.reached.clone(), self.open.clone());
        let wait = async move {
            reached.notify_one();
            open.cancelled().await;
        };
        Box::pin(futures::stream::once(wait).flat_map(move |()| inner.load(agent)))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_recovery_does_not_mistake_a_finished_child_for_a_cancelled_one() {
    let network = Network::new();
    let a = Node::start(&network, AgentId::new()).await;
    let service = AgentId::new();
    let b = Node::start(&network, service).await;
    let parent = Cx::for_test(&a.harness);
    let await_signal = json!({"kind": "await_signal"});
    let child = a.tree.spawn_remote(&parent, service, await_signal).await.unwrap();

    // The child finishes while its report cannot reach A, then B stops before reporting it.
    network.partition(&a.router);
    b.harness.address_of(child.id()).send(Signal::Interrupt).await.unwrap();
    while b.finish_cause(child.id()).is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    parent.cancel();
    b.harness.shutdown().await;

    // B recovers while A's cancel arrives, before it has loaded how the child ended.
    let reached = Arc::new(tokio::sync::Notify::new());
    let open = CancellationToken::new();
    let held = HeldLoads {
        inner: b.journal.clone(),
        held: child.id(),
        reached: reached.clone(),
        open: open.clone(),
    };
    let memory = b.journal.clone();
    let restart = tokio::spawn({
        let network = network.clone();
        async move { Node::restart_through(&network, service, memory, Arc::new(held)).await }
    });
    tokio::time::timeout(BOUND, reached.notified()).await.unwrap();
    let sent = crossed(&network, "harness_tree_cancel_child");
    network.heal(&a.router);
    while crossed(&network, "harness_tree_cancel_child") == sent {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    open.cancel();
    let restarted = restart.await.unwrap();

    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, None, "reported as it ended: {outcome:?}");
    assert_eq!(outcome.message.map(|m| m.text()).as_deref(), Some("interrupted"));
    a.harness.shutdown().await;
    restarted.harness.shutdown().await;
}

fn link_and_return(to: AgentId, child: Value) -> Value {
    json!({"kind": "link_and_return", "to": to, "child": child})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_cancel_reaches_the_descendants_of_a_finished_child() {
    let network = Network::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, AgentId::new()).await;
    let c = Node::start(&network, AgentId::new()).await;
    let mut c_events = c.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let payload = link_and_return(c.service(), await_cancel());
    let middle = a.tree.spawn_remote(&parent, b.service(), payload).await.unwrap();
    let leaf = next::<ChildSpawned, _>(&mut c_events, |s| Some(s.child)).await;

    let outcome = tokio::time::timeout(BOUND, middle.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.message.unwrap().text(), "linked", "the middle finished");
    assert_eq!(a.tree.open_children(parent.agent_id()), vec![middle.id()]);
    assert_eq!(a.count::<ChildReturned>(a.service()), 1);

    parent.cancel();
    assert_eq!(finished(&mut c_events, leaf).await, Some(CancelCause::Cancelled));
    for node in [a, b, c] {
        node.harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_child_detaches_once_its_descendants_close() {
    let network = Network::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, AgentId::new()).await;
    let c = Node::start(&network, AgentId::new()).await;
    let mut a_events = a.harness.subscribe();
    let mut c_events = c.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let payload = link_and_return(c.service(), json!({"kind": "await_signal"}));
    let middle = a.tree.spawn_remote(&parent, b.service(), payload).await.unwrap();
    let leaf = next::<ChildSpawned, _>(&mut c_events, |s| Some(s.child)).await;
    tokio::time::timeout(BOUND, middle.wait()).await.unwrap().unwrap();

    c.harness.address_of(leaf).send(Signal::Interrupt).await.unwrap();
    let id = middle.id();
    next::<ChildDetached, _>(&mut a_events, |d| (d.child == id).then_some(())).await;
    assert!(a.tree.open_children(parent.agent_id()).is_empty());
    for node in [a, b, c] {
        node.harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_reaches_the_descendants_of_a_middle_whose_runtime_restarted() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, service).await;
    let c = Node::start(&network, AgentId::new()).await;
    let mut c_events = c.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let payload = json!({"kind": "delegate", "to": c.service()});
    let middle = a.tree.spawn_remote(&parent, service, payload).await.unwrap();
    let leaf = next::<ChildSpawned, _>(&mut c_events, |s| Some(s.child)).await;

    b.harness.shutdown().await;
    let restarted = Node::restart(&network, service, b.journal.clone()).await;
    parent.cancel();
    assert_eq!(finished(&mut c_events, leaf).await, Some(CancelCause::Cancelled));
    let outcome = tokio::time::timeout(BOUND, middle.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled), "{outcome:?}");
    for node in [a, restarted, c] {
        node.harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_owner_tombstone_does_not_hide_the_owners_cancel() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let other = Node::start(&network, AgentId::new()).await;
    let mut a_events = a.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let link = a.tree.link_child(&parent, b.service()).await.unwrap();

    let intruder = Cx::for_test(&other.harness);
    let cancel = vec![Box::new(CancelChild { child: link.child }) as _];
    intruder.request(&intruder.address_of(b.service()), cancel).await.unwrap();
    parent.cancel();
    next::<ChildDetached, _>(&mut a_events, |_| Some(())).await;

    let sender = Cx::for_test(&a.harness);
    let request = SpawnChild { link: link.clone(), payload: await_cancel() };
    let reply = sender.request(&sender.address_of(b.service()), vec![Box::new(request)]).await;
    let reply = reply.unwrap();
    let reply = reply.content()[0].as_any().downcast_ref::<SpawnReply>().unwrap();
    assert_eq!(reply.outcome, SpawnOutcome::Cancelled, "the owner's cancel was recorded");
    assert_eq!(b.count::<ChildCancelled>(b.service()), 2);
    for node in [a, b, other] {
        node.harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_owner_tombstone_does_not_refuse_the_owners_spawn() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let other = Node::start(&network, AgentId::new()).await;
    let parent = Cx::for_test(&a.harness);
    let link = a.tree.link_child(&parent, b.service()).await.unwrap();

    let intruder = Cx::for_test(&other.harness);
    let cancel = vec![Box::new(CancelChild { child: link.child }) as _];
    intruder.request(&intruder.address_of(b.service()), cancel).await.unwrap();
    a.tree.spawn(&link, await_cancel()).await.unwrap();
    for node in [a, b, other] {
        node.harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_that_fails_the_child_services_journal_is_retried() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, service).await;
    let mut a_events = a.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let child = a.tree.spawn_remote(&parent, service, await_cancel()).await.unwrap();

    b.journal.fail_after(0);
    parent.cancel();
    let rejected = next::<CancelUndelivered, _>(&mut a_events, |u| Some(u.rejected)).await;
    assert!(!rejected, "the child service's own failure is not a rejection");

    b.harness.shutdown().await;
    b.journal.fail_after(usize::MAX);
    let restarted = Node::restart(&network, service, b.journal.clone()).await;
    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    a.harness.shutdown().await;
    restarted.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finish_that_fails_the_parent_services_journal_is_reported_again() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, service).await;
    let b = Node::start(&network, AgentId::new()).await;
    let parent = Cx::for_test(&a.harness);
    let payload = json!({"kind": "await_signal"});
    let child = a.tree.spawn_remote(&parent, b.service(), payload).await.unwrap();

    a.journal.fail_after(0);
    b.harness.address_of(child.id()).send(Signal::Interrupt).await.unwrap();
    let err = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap_err();
    assert!(matches!(err, Error::Journal(_)), "{err:?}");

    a.harness.shutdown().await;
    a.journal.fail_after(usize::MAX);
    let restarted = Node::restart(&network, service, a.journal.clone()).await;
    let outcome = tokio::time::timeout(BOUND, restarted.tree.wait(child.id())).await.unwrap();
    assert_eq!(outcome.unwrap().message.unwrap().text(), "interrupted");
    restarted.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_child_is_not_resumed() {
    let network = Network::new();
    let (a, b) =
        (Node::start(&network, AgentId::new()).await, Node::start(&network, AgentId::new()).await);
    let parent = Cx::for_test(&a.harness);
    let payload = json!({"kind": "reply", "text": "done"});
    let child = a.tree.spawn_remote(&parent, b.service(), payload).await.unwrap();
    tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();

    let err = b.tree.resume_child(child.id(), agent(AwaitCancel)).await.unwrap_err();
    assert!(matches!(err, Error::InvalidSpawn(ref m) if m.contains("finished")), "{err:?}");
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawn_recorded_but_never_run_is_forgotten_on_restart() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, service).await;
    let parent = Cx::for_test(&a.harness);
    let link = a.tree.link_child(&parent, service).await.unwrap();

    // The service crashed after recording the spawn and before the child ran.
    b.harness.shutdown().await;
    let intent = ChildSpawned {
        agent: service,
        child: link.child,
        parent: Some(parent.agent_id()),
        parent_service: a.service(),
    };
    b.journal.append(&[Arc::new(intent) as Arc<dyn Event>]).await.unwrap();
    let restarted = Node::restart(&network, service, b.journal.clone()).await;
    assert_eq!(restarted.count::<ChildNotSpawned>(service), 1);

    a.tree.spawn(&link, await_cancel()).await.unwrap();
    assert_eq!(restarted.count::<AgentSpawned>(link.child), 1);
    a.harness.shutdown().await;
    restarted.harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_start_leaves_the_layer_free_for_a_retry() {
    let network = Network::new();
    let layer = TreeLayer::new();
    let service = AgentId::new();
    let journal = MemoryJournal::new();
    let without_layer =
        Arc::new(Harness::builder().router(network.node()).journal(journal.clone()).build());
    let config = TreeConfig::new(service, journal.clone(), layer.clone());
    assert!(TreeNode::start(&without_layer, config).await.is_err());
    without_layer.shutdown().await;

    let with_layer = Harness::builder()
        .router(network.node())
        .journal(journal.clone())
        .layer_spawn(layer.clone())
        .build();
    let with_layer = Arc::new(with_layer);
    let config = TreeConfig::new(service, journal, layer);
    let tree = TreeNode::start(&with_layer, config).await.unwrap();
    assert_eq!(tree.service(), service);
    with_layer.shutdown().await;
}

/// A child whose policy returns a message it never appended to its history finishes; its runtime
/// restarts before the parent's service acknowledges the finish, and the report sent after the
/// restart must still carry the message the policy returned.
#[tokio::test(flavor = "multi_thread")]
async fn a_finish_reported_after_the_childs_runtime_restarts_keeps_its_message() {
    let network = Network::new();
    let service = AgentId::new();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, service).await;
    let mut b_events = b.harness.subscribe();
    let parent = Cx::for_test(&a.harness);
    let payload = json!({"kind": "await_signal"});
    let child = a.tree.spawn_remote(&parent, service, payload).await.unwrap();

    network.partition(&a.router);
    b.harness.address_of(child.id()).send(Signal::Interrupt).await.unwrap();
    assert_eq!(finished(&mut b_events, child.id()).await, None);
    b.harness.shutdown().await;
    let restarted = Node::restart(&network, service, b.journal.clone()).await;
    network.heal(&a.router);

    let outcome = tokio::time::timeout(BOUND, child.wait()).await.unwrap().unwrap();
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.message.map(|m| m.text()).as_deref(), Some("interrupted"));
    a.harness.shutdown().await;
    restarted.harness.shutdown().await;
}
