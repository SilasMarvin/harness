//! Reproducible runs of several tree services in one process: a current-thread runtime with a
//! paused clock, and a queued `Network` whose frames the test releases, reorders and drops. The
//! same operations must produce the same execution, so a failing sequence can be replayed and
//! shrunk.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Router;
use harness_core::Session;
use harness_testing::FrameKind;
use harness_testing::MemoryJournal;
use harness_testing::Network;
use harness_testing::ScriptedProvider;
use harness_testing::advance;
use harness_testing::settle;
use harness_tree::ChildLink;
use harness_tree::ChildSpawned;
use harness_tree::ChildSpec;
use harness_tree::Retry;
use harness_tree::TreeConfig;
use harness_tree::TreeLayer;
use harness_tree::TreeNode;
use serde_json::Value;
use serde_json::json;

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
        let router = network.node();
        let layer = TreeLayer::new();
        let harness = Harness::builder()
            .router(router.clone())
            .journal(journal.clone())
            .layer_spawn(layer.clone())
            .build();
        let harness = Arc::new(harness);
        let config =
            TreeConfig::new(service, journal.clone(), layer).factory(factory).retry(retry());
        let tree = TreeNode::start(&harness, config).await.unwrap();
        Self { harness, router, journal, tree }
    }

    /// Stop the runtime as a crash would: cut off, and recording nothing more.
    async fn crash(self, network: &Network) -> Arc<MemoryJournal> {
        network.partition(&self.router);
        self.journal.fail_after(0);
        self.harness.shutdown().await;
        self.journal.fail_after(usize::MAX);
        self.journal
    }

    fn service(&self) -> AgentId {
        self.tree.service()
    }

    fn count<E: Event>(&self, agent: AgentId) -> usize {
        self.journal.events_of(agent).iter().filter(|e| e.as_any().is::<E>()).count()
    }
}

const REQUEST_TIMEOUT: Duration = Duration::from_millis(300);

fn retry() -> Retry {
    Retry {
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(50),
        request_timeout: REQUEST_TIMEOUT,
        undelivered_after: 2,
    }
}

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(policy))
}

/// Builds `await_cancel` children, and `delegate` children that spawn an `await_cancel` child
/// through the service `to`.
fn factory(tree: &TreeNode, _link: &ChildLink, payload: Value) -> Result<ChildSpec> {
    let spec = match payload["kind"].as_str() {
        Some("delegate") => {
            let to = serde_json::from_value(payload["to"].clone())?;
            ChildSpec::prompt(agent(Delegate { tree: tree.clone(), to }), "")
        }
        _ => ChildSpec::prompt(agent(AwaitCancel), ""),
    };
    Ok(spec)
}

fn await_cancel() -> Value {
    json!({"kind": "await_cancel"})
}

fn delegate(to: AgentId) -> Value {
    json!({"kind": "delegate", "to": to})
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

/// Drives a queued network and records what happens, in order.
struct World {
    network: Arc<Network>,
    trace: Vec<String>,
}

impl World {
    fn new() -> Self {
        Self { network: Network::queued(), trace: Vec::new() }
    }

    fn note(&mut self, line: impl Into<String>) {
        self.trace.push(line.into());
    }

    fn frame(&self, index: usize) -> String {
        let info = &self.network.in_flight()[index];
        let json = &self.network.frames()[info.id];
        format!("{:?} {}->{} {}", info.kind, info.from, info.to, json)
    }

    /// Deliver the frame at `index`, then let everything it causes run.
    async fn release(&mut self, index: usize) {
        let frame = self.frame(index);
        let result = self.network.release(index).await;
        self.note(format!("release {frame} => {result:?}"));
        settle().await;
    }

    fn drop_frame(&mut self, index: usize) {
        let frame = self.frame(index);
        self.network.drop_frame(index);
        self.note(format!("drop {frame}"));
    }

    /// Release frames oldest first until none is in flight.
    async fn pump(&mut self) {
        while !self.network.in_flight().is_empty() {
            self.release(0).await;
        }
    }

    async fn advance(&mut self, duration: Duration) {
        self.note(format!("advance {duration:?}"));
        advance(duration).await;
    }

    /// The index of the oldest frame in flight of `kind` carrying `block`.
    fn find(&self, kind: FrameKind, block: &str) -> usize {
        let in_flight = self.network.in_flight();
        let found = in_flight.iter().find(|f| f.kind == kind && f.block == Some(block));
        found.unwrap_or_else(|| panic!("no {kind:?} {block} in flight: {in_flight:#?}")).index
    }

    fn journal(&mut self, name: &str, journal: &MemoryJournal) {
        for record in journal.records() {
            let event = serde_json::to_string(&record.event).unwrap();
            self.note(format!("journal {name} {} {event}", record.seq));
        }
    }
}

/// Three runtimes: A links a middle child on B that delegates to C, and a leaf on C. A's parent
/// is cancelled while C is partitioned, a cancel reply is lost, B crashes and restarts, and the
/// cancel lands once C heals.
async fn scenario() -> Vec<String> {
    let mut world = World::new();
    let network = world.network.clone();
    let (a, b, c) = (
        Node::start(&network, AgentId::new()).await,
        Node::start(&network, AgentId::new()).await,
        Node::start(&network, AgentId::new()).await,
    );
    let (b_service, c_service) = (b.service(), c.service());
    let parent = Cx::for_test(&a.harness);

    let middle = tokio::spawn({
        let (tree, parent) = (a.tree.clone(), parent.clone());
        async move { tree.spawn_remote(&parent, b_service, delegate(c_service)).await }
    });
    let leaf = tokio::spawn({
        let (tree, parent) = (a.tree.clone(), parent.clone());
        async move { tree.spawn_remote(&parent, c_service, await_cancel()).await }
    });
    settle().await;
    // Both spawn requests are in flight; deliver the later one first.
    assert_eq!(network.in_flight().len(), 2);
    world.release(1).await;
    world.release(0).await;
    world.pump().await;
    let middle = middle.await.unwrap().unwrap();
    let leaf = leaf.await.unwrap().unwrap();
    world.note(format!("spawned middle {} leaf {}", middle.id(), leaf.id()));
    let grandchild = c
        .journal
        .records()
        .iter()
        .rev()
        .find_map(|r| r.event.as_any().downcast_ref::<ChildSpawned>().map(|s| s.child));
    let grandchild = grandchild.unwrap();
    assert_ne!(grandchild, leaf.id());

    // C is cut off: A's cancel to C fails at once and is retried; the one to B is held.
    network.partition(&c.router);
    parent.cancel();
    settle().await;
    world.release(world.find(FrameKind::Request, "harness_tree_cancel_child")).await;
    // B cancelled the middle; its answer to A is lost, so A asks again after its timeout.
    world.drop_frame(world.find(FrameKind::Reply, "harness_tree_cancel_reply"));
    world.advance(Duration::from_millis(100)).await;

    // B crashes with the middle's cancel to C undelivered, and restarts from its journal.
    let journal = b.crash(&network).await;
    world.note("b crashed");
    let b = Node::restart(&network, b_service, journal).await;
    world.note("b restarted");
    world.advance(REQUEST_TIMEOUT).await;
    network.heal(&c.router);
    world.note("c healed");
    for _ in 0..20 {
        world.pump().await;
        world.advance(Duration::from_millis(50)).await;
    }

    let outcome = tokio::time::timeout(Duration::from_secs(1), leaf.wait()).await;
    world.note(format!("leaf {outcome:?}"));
    assert_eq!(outcome.unwrap().unwrap().cancel_cause, Some(CancelCause::Cancelled));
    let outcome = tokio::time::timeout(Duration::from_secs(1), middle.wait()).await;
    world.note(format!("middle {outcome:?}"));
    assert_eq!(outcome.unwrap().unwrap().cancel_cause, Some(CancelCause::Cancelled));
    assert_eq!(c.count::<AgentSpawned>(grandchild), 1);

    for node in [&a, &b, &c] {
        node.harness.shutdown().await;
    }
    world.journal("a", &a.journal);
    world.journal("b", &b.journal);
    world.journal("c", &c.journal);
    canonical(&world.trace)
}

/// `lines` with every UUID replaced by the order in which it first appears.
fn canonical(lines: &[String]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    lines
        .iter()
        .map(|line| {
            let mut out = String::new();
            let mut rest = line.as_str();
            while let Some((before, uuid, after)) = next_uuid(rest) {
                out.push_str(before);
                let n = seen.len();
                let ordinal = *seen.entry(uuid.to_string()).or_insert(n);
                out.push_str(&format!("#{ordinal}"));
                rest = after;
            }
            out.push_str(rest);
            out
        })
        .collect()
}

/// The first hyphenated UUID in `s`, with the text before and after it.
fn next_uuid(s: &str) -> Option<(&str, &str, &str)> {
    const SHAPE: [usize; 5] = [8, 4, 4, 4, 12];
    let bytes = s.as_bytes();
    (0..s.len().saturating_sub(35)).find_map(|start| {
        let mut at = start;
        for (i, len) in SHAPE.iter().enumerate() {
            if !bytes[at..at + len].iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            at += len;
            if i < 4 {
                if bytes[at] != b'-' {
                    return None;
                }
                at += 1;
            }
        }
        Some((&s[..start], &s[start..at], &s[at..]))
    })
}

fn run(scenario: impl std::future::Future<Output = Vec<String>>) -> Vec<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(scenario)
}

#[test]
fn the_same_operations_replay_identically() {
    let first = run(scenario());
    let second = run(scenario());
    if std::env::var_os("TRACE").is_some() {
        for line in &first {
            println!("{line}");
        }
    }
    assert_eq!(first.len(), second.len(), "the runs differ in length");
    for (i, (x, y)) in first.iter().zip(&second).enumerate() {
        assert_eq!(x, y, "the runs diverge at line {i}");
    }
}

/// A parent whose spawn reply is lost retries the spawn and gets the child it already has.
#[tokio::test(start_paused = true)]
async fn a_spawn_whose_reply_was_lost_is_retried_to_the_same_child() {
    let network = Network::queued();
    let a = Node::start(&network, AgentId::new()).await;
    let b = Node::start(&network, AgentId::new()).await;
    let parent = Cx::for_test(&a.harness);
    let link = a.tree.link_child(&parent, b.service()).await.unwrap();

    let spawn = |tree: TreeNode, link: ChildLink| {
        tokio::spawn(async move { tree.spawn(&link, await_cancel()).await })
    };
    let first = spawn(a.tree.clone(), link.clone());
    settle().await;
    network.release(0).await.unwrap();
    settle().await;
    let reply = network.drop_frame(0);
    assert_eq!((reply.kind, reply.block), (FrameKind::Reply, Some("harness_tree_spawn_reply")));
    assert_eq!(b.count::<AgentSpawned>(link.child), 1, "the child runs");
    advance(REQUEST_TIMEOUT).await;
    let err = first.await.unwrap().unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "got: {err:?}");

    let retried = spawn(a.tree.clone(), link.clone());
    settle().await;
    network.release_all().await.into_iter().for_each(|r| r.unwrap());
    settle().await;
    network.release_all().await.into_iter().for_each(|r| r.unwrap());
    settle().await;
    let child = retried.await.unwrap().unwrap();
    assert_eq!(child.id(), link.child);
    assert_eq!(b.count::<AgentSpawned>(link.child), 1, "the retry spawned nothing");
    assert_eq!(b.count::<ChildSpawned>(b.service()), 1);

    parent.cancel();
    for _ in 0..3 {
        settle().await;
        network.release_all().await;
    }
    settle().await;
    let outcome = child.wait().await.unwrap();
    assert_eq!(outcome.cancel_cause, Some(CancelCause::Cancelled));
    a.harness.shutdown().await;
    b.harness.shutdown().await;
}
