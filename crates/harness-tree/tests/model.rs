//! A model-based test of harness-tree. Three runtimes on a queued network grow random trees of
//! agents through spawns, finishes and cancels, while frames are released, reordered and lost,
//! nodes are partitioned, crash, restart, and have their tree service's journal fail. A plain tree
//! of the agents says which of them a cancel must reach and which it must not; every runtime's
//! journal is the ground truth it is checked against.
//!
//! Each test case owns a current-thread runtime with a paused clock, so the same operations
//! replay identically and a failing case shrinks. Rules never await anything that needs a frame
//! in flight: work that talks to other nodes runs in spawned tasks, driven by `settle`, releases
//! and `advance`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentHandle;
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
use harness_testing::MemoryJournal;
use harness_testing::Network;
use harness_testing::ScriptedProvider;
use harness_testing::advance;
use harness_testing::settle;
use harness_tree::CancelAcked;
use harness_tree::CancelRequested;
use harness_tree::ChildDetached;
use harness_tree::ChildLink;
use harness_tree::ChildOutcome;
use harness_tree::ChildReturned;
use harness_tree::ChildSpec;
use harness_tree::Retry;
use harness_tree::TreeConfig;
use harness_tree::TreeLayer;
use harness_tree::TreeNode;
use hegel::TestCase;
use hegel::generators as gs;
use serde_json::Value;
use serde_json::json;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

const NODES: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_BACKOFF: Duration = Duration::from_millis(50);
/// How long a worker waits before it asks again for a spawn that got no answer.
const SPAWN_RETRY: Duration = Duration::from_millis(50);
const ADVANCES: [u64; 5] = [10, 50, 100, 300, 1000];

fn retry() -> Retry {
    Retry {
        initial_backoff: Duration::from_millis(10),
        max_backoff: MAX_BACKOFF,
        request_timeout: REQUEST_TIMEOUT,
        undelivered_after: 2,
    }
}

/// A runtime's journal that can fail its tree service's next write.
struct NodeJournal {
    inner: Arc<MemoryJournal>,
    /// The service whose next write fails.
    fail_next_of: Mutex<Option<AgentId>>,
}

#[async_trait]
impl Journal for NodeJournal {
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<()> {
        let fail = {
            let mut fail_next_of = self.fail_next_of.lock().unwrap();
            let fail = fail_next_of.is_some_and(|s| events.iter().any(|e| e.agent() == Some(s)));
            if fail {
                *fail_next_of = None;
            }
            fail
        };
        if fail {
            return Err(Error::Journal("injected failure of the tree service's write".into()));
        }
        self.inner.append(events).await
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }
}

/// What the test tells a running worker to do.
enum Command {
    Finish,
    Cancel,
    /// Link a child to be spawned by the service `to`, answer with its id (or `None` if the link
    /// failed), then spawn it, retrying while its service does not answer.
    Spawn {
        to: AgentId,
        linked: oneshot::Sender<Option<AgentId>>,
    },
}

/// What every runtime shares with the test.
#[derive(Clone, Default)]
struct Env {
    /// The command channel of every worker whose policy is running.
    workers: Arc<Mutex<HashMap<AgentId, mpsc::UnboundedSender<Command>>>>,
    /// Every outcome a parent's `RemoteChild::wait` returned, by child.
    observed: Arc<Mutex<Vec<(AgentId, ChildOutcome)>>>,
}

impl Env {
    fn live(&self, agent: AgentId) -> bool {
        self.workers.lock().unwrap().contains_key(&agent)
    }

    fn send(&self, agent: AgentId, command: Command) {
        let workers = self.workers.lock().unwrap();
        let worker = workers.get(&agent).expect("the worker is running");
        assert!(worker.send(command).is_ok(), "the worker takes commands");
    }
}

/// Every root and child: runs until told to finish or cancelled, and links children on command.
struct Worker {
    tree: TreeNode,
    env: Env,
}

fn worker(tree: &TreeNode, env: &Env) -> Agent {
    let policy = Worker { tree: tree.clone(), env: env.clone() };
    Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(policy))
}

/// Removes a worker's command channel when its policy returns.
struct Registered {
    env: Env,
    agent: AgentId,
    commands: mpsc::UnboundedSender<Command>,
}

impl Drop for Registered {
    fn drop(&mut self) {
        let mut workers = self.env.workers.lock().unwrap();
        if workers.get(&self.agent).is_some_and(|c| c.same_channel(&self.commands)) {
            workers.remove(&self.agent);
        }
    }
}

#[async_trait]
impl Policy for Worker {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let cx = session.cx().clone();
        let (tx, mut commands) = mpsc::unbounded_channel();
        self.env.workers.lock().unwrap().insert(cx.agent_id(), tx.clone());
        let _registered = Registered { env: self.env.clone(), agent: cx.agent_id(), commands: tx };
        let cancelled = cx.cancel_token();
        loop {
            let command = tokio::select! {
                biased;
                _ = cancelled.cancelled() => return Err(Error::Cancelled),
                command = commands.recv() => command,
            };
            match command {
                // Returned without being appended, so outcomes rely on AgentFinished alone.
                Some(Command::Finish) => return Ok(Arc::new(Message::assistant("finished"))),
                Some(Command::Cancel) => cx.cancel(),
                Some(Command::Spawn { to, linked }) => self.spawn_child(&cx, to, linked),
                None => {}
            }
        }
    }
}

impl Worker {
    fn spawn_child(&self, cx: &Cx, to: AgentId, linked: oneshot::Sender<Option<AgentId>>) {
        let (tree, cx, env) = (self.tree.clone(), cx.clone(), self.env.clone());
        tokio::spawn(async move {
            let Ok(link) = tree.link_child(&cx, to).await else {
                let _ = linked.send(None);
                return;
            };
            let _ = linked.send(Some(link.child));
            loop {
                match tree.spawn(&link, json!({})).await {
                    Err(Error::Unreachable(_)) => tokio::time::sleep(SPAWN_RETRY).await,
                    Ok(child) => {
                        if let Ok(outcome) = child.wait().await {
                            env.observed.lock().unwrap().push((link.child, outcome));
                        }
                        return;
                    }
                    Err(_) => return,
                }
            }
        });
    }
}

/// One simulated runtime with its tree service.
struct Node {
    service: AgentId,
    journal: Arc<NodeJournal>,
    router: Arc<dyn Router>,
    harness: Arc<Harness>,
    tree: TreeNode,
    /// The handle of each root running here.
    roots: Vec<(AgentId, AgentHandle)>,
    /// The service's next write fails, or has failed, so the node needs a restart.
    failing: bool,
}

impl Node {
    /// A runtime on a new network node, starting the service `service` from `journal`.
    async fn start(
        network: &Arc<Network>,
        service: AgentId,
        journal: Arc<NodeJournal>,
        env: &Env,
        partitioned: bool,
    ) -> Self {
        let router = network.node();
        if partitioned {
            network.partition(&router);
        }
        let layer = TreeLayer::new();
        let harness = Harness::builder()
            .router(router.clone())
            .journal(journal.clone())
            .layer_spawn(layer.clone())
            .build();
        let harness = Arc::new(harness);
        let env = env.clone();
        let factory = move |tree: &TreeNode, _: &ChildLink, _: Value| {
            Ok(ChildSpec::prompt(worker(tree, &env), ""))
        };
        let config =
            TreeConfig::new(service, journal.clone(), layer).factory(factory).retry(retry());
        let tree = TreeNode::start(&harness, config).await.expect("the tree service starts");
        Self { service, journal, router, harness, tree, roots: Vec::new(), failing: false }
    }

    fn records(&self) -> Vec<Record> {
        self.journal.inner.records()
    }
}

/// An agent of the model.
struct Member {
    id: AgentId,
    parent: Option<usize>,
    /// The node that runs it (or would have, for a child never spawned).
    node: usize,
    /// The step at which it was linked, for a child.
    linked_at: u64,
    /// The step at which the test cancelled it.
    cancelled_at: Option<u64>,
    /// The step at which the test told it to finish.
    finish_at: Option<u64>,
    /// A restart refused to resume it because its link's owner had cancelled it.
    refused: bool,
}

struct World {
    network: Arc<Network>,
    nodes: Vec<Node>,
    partitioned: [bool; NODES],
    /// The steps at which each node crashed or restarted.
    restarted_at: [Vec<u64>; NODES],
    env: Env,
    agents: Vec<Member>,
    step: u64,
}

impl World {
    /// Three runtimes with one root each.
    async fn new() -> Self {
        let network = Network::queued();
        let env = Env::default();
        let mut nodes = Vec::new();
        for _ in 0..NODES {
            let journal = Arc::new(NodeJournal {
                inner: MemoryJournal::new(),
                fail_next_of: Mutex::new(None),
            });
            nodes.push(Node::start(&network, AgentId::new(), journal, &env, false).await);
        }
        let mut world = Self {
            network,
            nodes,
            partitioned: [false; NODES],
            restarted_at: Default::default(),
            env,
            agents: Vec::new(),
            step: 0,
        };
        for node in 0..NODES {
            world.spawn_root(node).await;
        }
        world
    }

    fn live(&self) -> Vec<usize> {
        (0..self.agents.len()).filter(|&i| self.env.live(self.agents[i].id)).collect()
    }

    /// `i`, then its ancestors, nearest first.
    fn chain(&self, i: usize) -> Vec<usize> {
        let mut chain = vec![i];
        let mut parent = self.agents[i].parent;
        while let Some(p) = parent {
            chain.push(p);
            parent = self.agents[p].parent;
        }
        chain
    }

    /// Whether a cancel may reach `i`: it or an ancestor was cancelled before `i` was told to
    /// finish, if it ever was.
    fn may_cancel(&self, i: usize) -> bool {
        let finish = self.agents[i].finish_at;
        let cancelled = |&x: &usize| self.agents[x].cancelled_at;
        self.chain(i).iter().filter_map(cancelled).any(|t| finish.is_none_or(|f| f > t))
    }

    /// Whether a cancel must reach `i`: it or an ancestor was cancelled and `i` was never told to
    /// finish.
    fn must_cancel(&self, i: usize) -> bool {
        if self.agents[i].finish_at.is_some() {
            return false;
        }
        let chain = self.chain(i);
        chain.iter().enumerate().any(|(k, &x)| {
            let Some(t) = self.agents[x].cancelled_at else { return false };
            // The documented limitation: once a normally finished middle's runtime restarts, no
            // run of it is left to watch, so a later cancel of its ancestors need not reach its
            // descendants.
            let unwatched = chain[..k].iter().skip(1).any(|&m| {
                let restarts = &self.restarted_at[self.agents[m].node];
                self.agents[m]
                    .finish_at
                    .is_some_and(|f| f < t && restarts.iter().any(|&r| f < r && r < t))
            });
            !unwatched
        })
    }

    fn events_of(&self, agent: AgentId) -> Vec<Arc<dyn Event>> {
        self.nodes.iter().flat_map(|n| n.journal.inner.events_of(agent)).collect()
    }

    fn label(&self, i: usize) -> String {
        let a = &self.agents[i];
        match a.parent {
            None => format!("#{i} (root on node {})", a.node),
            Some(p) => format!("#{i} (child of #{p} on node {})", a.node),
        }
    }

    async fn spawn_root(&mut self, node: usize) -> String {
        let n = &mut self.nodes[node];
        let spawn = n.harness.spawn(worker(&n.tree, &self.env)).prompt("").execute();
        let handle = spawn.await.expect("a root spawns");
        let id = handle.id();
        n.roots.push((id, handle));
        self.agents.push(Member {
            id,
            parent: None,
            node,
            linked_at: self.step,
            cancelled_at: None,
            finish_at: None,
            refused: false,
        });
        settle().await;
        format!("spawned root #{} on node {node}", self.agents.len() - 1)
    }

    async fn spawn_child(&mut self, parent: usize, node: usize) -> String {
        let (linked, answer) = oneshot::channel();
        let to = self.nodes[node].service;
        self.env.send(self.agents[parent].id, Command::Spawn { to, linked });
        settle().await;
        match answer.now_or_never() {
            Some(Ok(Some(id))) => {
                self.agents.push(Member {
                    id,
                    parent: Some(parent),
                    node,
                    linked_at: self.step,
                    cancelled_at: None,
                    finish_at: None,
                    refused: false,
                });
                format!("linked {}", self.label(self.agents.len() - 1))
            }
            Some(Ok(None)) => format!("#{parent} could not link a child on node {node}"),
            _ => panic!("#{parent}'s link to node {node} was neither made nor refused"),
        }
    }

    async fn finish(&mut self, i: usize) -> String {
        self.env.send(self.agents[i].id, Command::Finish);
        self.agents[i].finish_at = Some(self.step);
        settle().await;
        format!("finished {}", self.label(i))
    }

    async fn cancel(&mut self, i: usize) -> String {
        let a = &self.agents[i];
        if a.parent.is_some() {
            self.env.send(a.id, Command::Cancel);
        } else {
            let roots = &self.nodes[a.node].roots;
            let (_, handle) = roots.iter().find(|(id, _)| *id == a.id).expect("a live root");
            handle.cancel();
        }
        self.agents[i].cancelled_at = Some(self.step);
        settle().await;
        format!("cancelled {}", self.label(i))
    }

    fn frame(&self, index: usize) -> String {
        let info = &self.network.in_flight()[index];
        format!("{:?} {:?} {}->{}", info.kind, info.block, info.from, info.to)
    }

    async fn release(&mut self, index: usize) -> String {
        let frame = self.frame(index);
        let result = self.network.release(index).await;
        settle().await;
        format!("released {frame}: {result:?}")
    }

    fn drop_frame(&mut self, index: usize) -> String {
        let frame = self.frame(index);
        self.network.drop_frame(index);
        format!("dropped {frame}")
    }

    fn partition(&mut self, node: usize, cut: bool) {
        self.partitioned[node] = cut;
        if cut {
            self.network.partition(&self.nodes[node].router);
        } else {
            self.network.heal(&self.nodes[node].router);
        }
    }

    fn fail_journal(&mut self, node: usize) {
        let n = &mut self.nodes[node];
        *n.journal.fail_next_of.lock().unwrap() = Some(n.service);
        n.failing = true;
    }

    /// Stop the node, by a crash (cut off, recording nothing more) or a graceful shutdown, and
    /// start it again from its journal: its service, then its roots and hosted children that
    /// were running.
    async fn rebuild(&mut self, node: usize, crash: bool) -> String {
        let n = &self.nodes[node];
        let before = n.records().len();
        if crash {
            self.network.partition(&n.router);
            n.journal.inner.fail_after(0);
        }
        let shutdown = tokio::time::timeout(Duration::from_secs(60), n.harness.shutdown());
        shutdown.await.expect("the runtime shuts down");
        n.journal.inner.fail_after(usize::MAX);
        *n.journal.fail_next_of.lock().unwrap() = None;
        for record in &n.records()[before..] {
            let finished = record.event.as_any().downcast_ref::<AgentFinished>();
            if let Some(f) = finished.filter(|f| f.cancel_cause == Some(CancelCause::Cancelled)) {
                panic!("S2: stopping node {node} cancelled {}", f.agent);
            }
        }

        let (service, journal) = (n.service, n.journal.clone());
        let partitioned = self.partitioned[node];
        let fresh = Node::start(&self.network, service, journal, &self.env, partitioned).await;
        drop(std::mem::replace(&mut self.nodes[node], fresh));
        self.restarted_at[node].push(self.step);

        let mut resumed = Vec::new();
        for i in 0..self.agents.len() {
            let a = &self.agents[i];
            let n = &self.nodes[node];
            if a.node != node || !stopped_while_running(&n.journal.inner.events_of(a.id)) {
                continue;
            }
            let agent = worker(&n.tree, &self.env);
            if a.parent.is_none() {
                let spawn = n.harness.spawn(agent).resume_from(a.id).execute();
                let handle = spawn.await.unwrap_or_else(|e| panic!("resuming root #{i}: {e}"));
                self.nodes[node].roots.push((a.id, handle));
            } else {
                match n.tree.resume_child(a.id, agent).await {
                    Ok(()) => {}
                    Err(Error::Cancelled) => {
                        assert!(self.may_cancel(i), "S1: resuming #{i} was refused as cancelled");
                        self.agents[i].refused = true;
                    }
                    Err(e) => panic!("resuming child #{i}: {e}"),
                }
            }
            resumed.push(i);
        }
        settle().await;
        let how = if crash { "crashed" } else { "restarted" };
        format!("{how} node {node}, resumed {resumed:?}")
    }

    /// Heal every node, restart those whose service failed, and deliver every frame, advancing
    /// time until nothing is left in flight for longer than any timeout.
    async fn quiesce(&mut self) {
        for node in 0..NODES {
            if self.nodes[node].failing {
                self.rebuild(node, false).await;
            }
            if self.partitioned[node] {
                self.partition(node, false);
            }
        }
        let mut quiet = Duration::ZERO;
        for _ in 0..400 {
            if self.network.in_flight().is_empty() {
                if quiet > 2 * (REQUEST_TIMEOUT + MAX_BACKOFF + SPAWN_RETRY) {
                    break;
                }
            } else {
                quiet = Duration::ZERO;
                while !self.network.in_flight().is_empty() {
                    let _ = self.network.release(0).await;
                    settle().await;
                }
            }
            advance(MAX_BACKOFF).await;
            quiet += MAX_BACKOFF;
        }
    }

    // Safety: checked after every rule.

    /// S1: only agents that the model lets a cancel reach are cancelled. S2: a tree service is
    /// never cancelled.
    fn check_cancels(&self) {
        for i in 0..self.agents.len() {
            for event in self.events_of(self.agents[i].id) {
                let Some(f) = event.as_any().downcast_ref::<AgentFinished>() else { continue };
                if f.cancel_cause == Some(CancelCause::Cancelled) {
                    assert!(
                        self.may_cancel(i),
                        "S1: {} was cancelled, but neither it nor an ancestor was cancelled \
                         while it ran",
                        self.label(i)
                    );
                }
            }
        }
        for node in &self.nodes {
            for event in node.journal.inner.events_of(node.service) {
                let Some(f) = event.as_any().downcast_ref::<AgentFinished>() else { continue };
                assert_ne!(f.cancel_cause, Some(CancelCause::Cancelled), "S2: a service");
            }
        }
    }

    /// S3: each agent is spawned fresh at most once, in one runtime.
    fn check_single_spawn(&self) {
        for (i, a) in self.agents.iter().enumerate() {
            let fresh: Vec<usize> = (0..NODES)
                .map(|n| {
                    let events = self.nodes[n].journal.inner.events_of(a.id);
                    events
                        .iter()
                        .filter_map(|e| e.as_any().downcast_ref::<AgentSpawned>())
                        .filter(|s| !s.resumed)
                        .count()
                })
                .collect();
            assert!(fresh.iter().sum::<usize>() <= 1, "S3: #{i} spawned fresh {fresh:?} times");
            let hosts = (0..NODES).filter(|&n| {
                self.nodes[n]
                    .journal
                    .inner
                    .events_of(a.id)
                    .iter()
                    .any(|e| e.as_any().is::<AgentSpawned>())
            });
            assert!(hosts.count() <= 1, "S3: #{i} ran in more than one runtime");
        }
    }

    /// S4: an agent that finished other than by a shutdown never runs or finishes again, and a
    /// parent's service records one outcome per child.
    fn check_outcomes_fixed(&self) {
        for (i, a) in self.agents.iter().enumerate() {
            let mut ended = false;
            for event in self.events_of(a.id) {
                let any = event.as_any();
                if any.is::<AgentSpawned>() || any.is::<AgentFinished>() {
                    assert!(!ended, "S4: #{i} ran or finished again after it finished");
                }
                if any.downcast_ref::<AgentFinished>().is_some_and(|f| !stopped_by_shutdown(f)) {
                    ended = true;
                }
            }
        }
        for node in &self.nodes {
            let mut outcomes: HashMap<AgentId, String> = HashMap::new();
            for event in node.journal.inner.events_of(node.service) {
                let any = event.as_any();
                let recorded = if let Some(r) = any.downcast_ref::<ChildReturned>() {
                    (r.child, &r.outcome)
                } else if let Some(d) = any.downcast_ref::<ChildDetached>() {
                    (d.child, &d.outcome)
                } else {
                    continue;
                };
                let outcome = serde_json::to_string(recorded.1).unwrap();
                let first = outcomes.entry(recorded.0).or_insert_with(|| outcome.clone());
                assert_eq!(*first, outcome, "S4: the outcome of {} changed", recorded.0);
            }
        }
    }

    // Liveness: checked once the world is quiet.

    async fn check_quiet(&mut self) {
        let in_flight = self.network.in_flight();
        assert!(in_flight.is_empty(), "L3: frames still in flight: {in_flight:#?}");

        for i in 0..self.agents.len() {
            let a = &self.agents[i];
            let events = self.events_of(a.id);
            let spawned = events.iter().any(|e| e.as_any().is::<AgentSpawned>());
            let finish = last_finish(&events);
            let cancelled = finish.is_some_and(|f| f.cancel_cause == Some(CancelCause::Cancelled));
            if self.must_cancel(i) {
                assert!(
                    !spawned || cancelled || a.refused,
                    "L1: {} was cancelled with an ancestor but ended {finish:?}",
                    self.label(i)
                );
            } else if !self.may_cancel(i) && a.finish_at.is_none() {
                // The worker's spawn loop runs in its parent's runtime and dies with it.
                let spawner_lost = a.parent.is_some_and(|p| {
                    self.restarted_at[self.agents[p].node].iter().any(|&r| r > a.linked_at)
                });
                assert!(
                    spawned || spawner_lost,
                    "L2: {} was linked, never cancelled, and never spawned",
                    self.label(i)
                );
                if spawned {
                    assert!(
                        self.env.live(a.id) && finish.is_none(),
                        "L2: {} is no longer running: {finish:?}",
                        self.label(i)
                    );
                }
            }
        }

        for node in &self.nodes {
            let mut pending: Vec<AgentId> = Vec::new();
            for event in node.journal.inner.events_of(node.service) {
                let any = event.as_any();
                if let Some(r) = any.downcast_ref::<CancelRequested>() {
                    pending.extend(&r.children);
                } else if let Some(a) = any.downcast_ref::<CancelAcked>() {
                    pending.retain(|c| *c != a.child);
                } else if let Some(d) = any.downcast_ref::<ChildDetached>() {
                    pending.retain(|c| *c != d.child);
                }
            }
            assert!(pending.is_empty(), "L3: cancels of {pending:?} are still pending");
        }

        for (n, node) in self.nodes.iter().enumerate() {
            let replayed = node.tree.replayed_state().await.expect("the journal loads");
            assert_eq!(node.tree.durable_state(), replayed, "L4: node {n}'s live state");
        }

        let mut observed = self.env.observed.lock().unwrap().clone();
        for a in &self.agents {
            let Some(parent) = a.parent else { continue };
            let tree = &self.nodes[self.agents[parent].node].tree;
            if let Some(Ok(outcome)) = tree.wait(a.id).now_or_never() {
                observed.push((a.id, outcome));
            }
        }
        for (child, outcome) in observed {
            let i = self.agents.iter().position(|a| a.id == child).expect("a model agent");
            let events = self.events_of(child);
            if let Err(e) = outcome_matches(&outcome, &events) {
                panic!("L5: the outcome of {} {e}: {outcome:?}", self.label(i));
            }
        }
    }

    async fn shutdown(&self) {
        for node in &self.nodes {
            node.harness.shutdown().await;
        }
    }
}

/// The `AgentFinished` ending the agent's latest run.
fn last_finish(events: &[Arc<dyn Event>]) -> Option<&AgentFinished> {
    let mut finish = None;
    for event in events {
        let any = event.as_any();
        if any.is::<AgentSpawned>() {
            finish = None;
        } else if let Some(f) = any.downcast_ref::<AgentFinished>() {
            finish = Some(f);
        }
    }
    finish
}

fn stopped_by_shutdown(f: &AgentFinished) -> bool {
    f.cancel_cause == Some(CancelCause::ShutDown)
        || f.error.as_deref() == Some(&Error::ShutDown.to_string())
}

/// Whether the agent ran and its latest run was stopped by a shutdown or crash.
fn stopped_while_running(events: &[Arc<dyn Event>]) -> bool {
    events.iter().any(|e| e.as_any().is::<AgentSpawned>())
        && last_finish(events).is_none_or(stopped_by_shutdown)
}

/// Whether a parent's view of how its child ended agrees with the child's journal.
fn outcome_matches(
    outcome: &ChildOutcome,
    events: &[Arc<dyn Event>],
) -> std::result::Result<(), String> {
    let spawned = events.iter().any(|e| e.as_any().is::<AgentSpawned>());
    let cancelled = ChildOutcome::cancelled();
    let is_cancelled = outcome.message.is_none()
        && outcome.error == cancelled.error
        && outcome.cancel_cause == cancelled.cancel_cause;
    match last_finish(events) {
        _ if !spawned => {
            let not_spawned = outcome.cancel_cause.is_none() && outcome.error.is_some();
            if is_cancelled || not_spawned {
                return Ok(());
            }
            Err("claims a run the child never had".into())
        }
        Some(f) if !stopped_by_shutdown(f) => {
            let json = |m: Option<&Message>| serde_json::to_value(m).unwrap();
            if f.error == outcome.error
                && f.cancel_cause == outcome.cancel_cause
                && json(f.message.as_deref()) == json(outcome.message.as_ref())
            {
                return Ok(());
            }
            Err(format!("differs from its journal's {f:?}"))
        }
        // A child whose runtime was down when its cancel arrived is not resumed.
        _ if is_cancelled => Ok(()),
        finish => Err(format!("was reported while its journal says it runs ({finish:?})")),
    }
}

/// A test case's runtime and world.
struct Sim {
    world: World,
    runtime: Runtime,
}

impl Sim {
    fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let world = runtime.block_on(World::new());
        Self { world, runtime }
    }

    /// Advance the model's clock and run `op` on the world.
    fn run<T>(&mut self, op: impl AsyncFnOnce(&mut World) -> T) -> T {
        let Sim { world, runtime } = self;
        world.step += 1;
        runtime.block_on(op(world))
    }
}

/// The state machine: a handle on the test case's `Sim`, which the test keeps to check the
/// quiet world once the rules are done.
struct Model(Rc<RefCell<Sim>>);

fn node(tc: &TestCase) -> usize {
    tc.draw(gs::integers::<usize>().max_value(NODES - 1))
}

fn index(tc: &TestCase, len: usize) -> usize {
    tc.assume(len > 0);
    tc.draw(gs::integers::<usize>().max_value(len - 1))
}

#[hegel::state_machine]
impl Model {
    #[rule]
    fn spawn_root(&mut self, tc: TestCase) {
        let node = node(&tc);
        let note = self.0.borrow_mut().run(async |w| w.spawn_root(node).await);
        tc.note(&note);
    }

    #[rule(weight = 3.0)]
    fn spawn_child(&mut self, tc: TestCase) {
        let live = self.0.borrow().world.live();
        let parent = live[index(&tc, live.len())];
        let node = node(&tc);
        let note = self.0.borrow_mut().run(async |w| w.spawn_child(parent, node).await);
        tc.note(&note);
    }

    #[rule]
    fn finish(&mut self, tc: TestCase) {
        let live = self.0.borrow().world.live();
        let agent = live[index(&tc, live.len())];
        let note = self.0.borrow_mut().run(async |w| w.finish(agent).await);
        tc.note(&note);
    }

    #[rule]
    fn cancel(&mut self, tc: TestCase) {
        let live = self.0.borrow().world.live();
        let agent = live[index(&tc, live.len())];
        let note = self.0.borrow_mut().run(async |w| w.cancel(agent).await);
        tc.note(&note);
    }

    #[rule(weight = 0.5)]
    fn partition(&mut self, tc: TestCase) {
        let node = node(&tc);
        tc.assume(!self.0.borrow().world.partitioned[node]);
        self.0.borrow_mut().run(async |w| w.partition(node, true));
        tc.note(&format!("partitioned node {node}"));
    }

    #[rule(weight = 0.5)]
    fn heal(&mut self, tc: TestCase) {
        let node = node(&tc);
        tc.assume(self.0.borrow().world.partitioned[node]);
        self.0.borrow_mut().run(async |w| w.partition(node, false));
        tc.note(&format!("healed node {node}"));
    }

    #[rule(weight = 5.0)]
    fn release(&mut self, tc: TestCase) {
        let frames = self.0.borrow().world.network.in_flight().len();
        let frame = index(&tc, frames);
        let note = self.0.borrow_mut().run(async |w| w.release(frame).await);
        tc.note(&note);
    }

    #[rule]
    fn drop_frame(&mut self, tc: TestCase) {
        let frames = self.0.borrow().world.network.in_flight().len();
        let frame = index(&tc, frames);
        let note = self.0.borrow_mut().run(async |w| w.drop_frame(frame));
        tc.note(&note);
    }

    #[rule(weight = 2.0)]
    fn advance(&mut self, tc: TestCase) {
        let millis = ADVANCES[index(&tc, ADVANCES.len())];
        self.0.borrow_mut().run(async |_| advance(Duration::from_millis(millis)).await);
        tc.note(&format!("advanced {millis}ms"));
    }

    #[rule(weight = 0.5)]
    fn crash(&mut self, tc: TestCase) {
        let node = node(&tc);
        let note = self.0.borrow_mut().run(async |w| w.rebuild(node, true).await);
        tc.note(&note);
    }

    #[rule(weight = 0.5)]
    fn restart(&mut self, tc: TestCase) {
        let node = node(&tc);
        let note = self.0.borrow_mut().run(async |w| w.rebuild(node, false).await);
        tc.note(&note);
    }

    #[rule(weight = 0.3)]
    fn journal_fail(&mut self, tc: TestCase) {
        let node = node(&tc);
        tc.assume(!self.0.borrow().world.nodes[node].failing);
        self.0.borrow_mut().run(async |w| w.fail_journal(node));
        tc.note(&format!("the service of node {node} fails its next write"));
    }

    #[invariant(always_run)]
    fn cancels_reach_only_doomed_agents(&mut self, _: TestCase) {
        self.0.borrow().world.check_cancels();
    }

    #[invariant(always_run)]
    fn each_agent_is_spawned_once(&mut self, _: TestCase) {
        self.0.borrow().world.check_single_spawn();
    }

    #[invariant(always_run)]
    fn finished_outcomes_never_change(&mut self, _: TestCase) {
        self.0.borrow().world.check_outcomes_fixed();
    }
}

#[hegel::test(test_cases = 200)]
fn the_tree_agrees_with_its_model(tc: TestCase) {
    let sim = Rc::new(RefCell::new(Sim::new()));
    hegel::stateful::machine(Model(sim.clone())).steps(60).run(tc.clone());
    let mut sim = sim.borrow_mut();
    tc.note("Quiescing: healing, restarting failed services and delivering every frame.");
    sim.run(async |w| {
        w.quiesce().await;
        w.check_outcomes_fixed();
        w.check_cancels();
        w.check_quiet().await;
        w.shutdown().await;
    });
}
