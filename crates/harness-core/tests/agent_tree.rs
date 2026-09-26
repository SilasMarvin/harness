//! The agent tree: lineage and depth for local, remote, and resumed agents; placing a `Harness`
//! spawn under a caller's token and lineage; adopting an id; and telling shutdown from cancel.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::CancelCause;
use harness_core::CancelScope;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::Spawn;
use harness_core::SpawnReq;
use harness_testing::MemoryJournal;
use harness_testing::Network;
use harness_testing::ScriptedProvider;

type Seen = Arc<Mutex<Vec<(AgentId, Lineage, usize)>>>;

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(policy))
}

/// Records its id, lineage, and depth, then spawns a local child with the same policy until
/// `levels` agents deep, and joins it.
#[derive(Clone)]
struct Nest {
    seen: Seen,
    levels: usize,
}

#[async_trait]
impl Policy for Nest {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        self.seen.lock().unwrap().push((cx.agent_id(), cx.lineage().clone(), cx.depth()));
        if self.levels > 1 {
            let child = Nest { seen: self.seen.clone(), levels: self.levels - 1 };
            cx.spawn(agent(child)).prompt("").execute().await?.join().await?;
        }
        Ok(Arc::new(Message::assistant("")))
    }
}

type Causes = Arc<Mutex<Vec<(AgentId, Option<CancelCause>)>>>;

/// Waits for its token, then reports its cancel cause and fails with `Cancelled`. With `child`
/// set, first spawns a local child with the same policy and joins it after the cancel.
#[derive(Clone)]
struct AwaitCancel {
    child: bool,
    causes: Causes,
}

#[async_trait]
impl Policy for AwaitCancel {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let cx = session.cx().clone();
        let child = match self.child {
            true => {
                let policy = AwaitCancel { child: false, causes: self.causes.clone() };
                Some(cx.spawn(agent(policy)).prompt("").execute().await?)
            }
            false => None,
        };
        cx.cancel_token().cancelled().await;
        if let Some(child) = child {
            let _ = child.join().await;
        }
        self.causes.lock().unwrap().push((cx.agent_id(), cx.cancel_cause()));
        Err(Error::Cancelled)
    }
}

fn finish_error(journal: &MemoryJournal, id: AgentId) -> Option<String> {
    journal
        .events_of(id)
        .iter()
        .find_map(|e| e.as_any().downcast_ref::<AgentFinished>())
        .expect("AgentFinished is journaled")
        .error
        .clone()
}

type Depths = Arc<Mutex<Vec<(Option<AgentId>, usize)>>>;

/// Records the lineage every spawn reports and rejects spawns deeper than `max`.
struct MaxDepth {
    max: usize,
    seen: Depths,
}

#[async_trait]
impl Middleware<Spawn> for MaxDepth {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        self.seen.lock().unwrap().push((req.parent(), req.depth()));
        assert_eq!(req.lineage().depth(), req.depth());
        if req.depth() > self.max {
            return Err(Error::BudgetExceeded("depth".into()));
        }
        next.run(req).await
    }
}

fn spawned_lineages(journal: &MemoryJournal, id: AgentId) -> Vec<(Lineage, bool)> {
    journal
        .events_of(id)
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<AgentSpawned>())
        .map(|s| (s.lineage.clone(), s.resumed))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn local_children_and_grandchildren_carry_their_lineage() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let seen = Seen::default();
    let policy = Nest { seen: seen.clone(), levels: 3 };
    harness.spawn(agent(policy)).prompt("").execute().await.unwrap().join().await.unwrap();

    let seen = seen.lock().unwrap().clone();
    let [(root, root_lineage, 1), (child, child_lineage, 2), (grandchild, grand_lineage, 3)] =
        &seen[..]
    else {
        panic!("expected three agents at depths 1, 2, 3: {seen:?}");
    };
    assert_eq!(*root_lineage, Lineage::root());
    assert_eq!(child_lineage.ancestors(), &[*root]);
    assert_eq!(grand_lineage.ancestors(), &[*child, *root]);
    assert_eq!(spawned_lineages(&journal, *grandchild), vec![(grand_lineage.clone(), false)]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn child_of_places_an_agent_under_a_parent_in_another_runtime() {
    let network = Network::new();
    let journal = MemoryJournal::new();
    let a = Harness::builder().router(network.node()).build();
    let depths = Depths::default();
    let b = Harness::builder()
        .router(network.node())
        .journal(journal.clone())
        .layer_spawn(Arc::new(MaxDepth { max: 3, seen: depths.clone() }))
        .build();
    let parent = Cx::for_test(&a);
    let scope = CancelScope::new();

    let seen = Seen::default();
    let policy = Nest { seen: seen.clone(), levels: 3 };
    let handle = b
        .spawn(agent(policy))
        .prompt("")
        .child_of(parent.child_lineage())
        .under(&scope)
        .execute()
        .await
        .unwrap();
    let child = handle.id();
    let err = handle.join().await.unwrap_err();
    assert!(matches!(err, Error::BudgetExceeded(ref what) if what == "depth"), "got: {err:?}");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "the depth-4 grandchild is rejected: {seen:?}");
    assert_eq!(seen[0], (child, Lineage::new(vec![parent.agent_id()]), 2));
    assert_eq!(seen[1].1.ancestors(), &[child, parent.agent_id()]);
    assert_eq!(seen[1].2, 3);
    assert_eq!(
        *depths.lock().unwrap(),
        vec![(Some(parent.agent_id()), 2), (Some(child), 3), (Some(seen[1].0), 4)]
    );
    assert_eq!(spawned_lineages(&journal, child), vec![(parent.child_lineage(), false)]);
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_middleware_rejects_a_child_of_spawn_by_its_depth() {
    let seen = Depths::default();
    let harness =
        Harness::builder().layer_spawn(Arc::new(MaxDepth { max: 2, seen: seen.clone() })).build();
    let deep = Lineage::root().child(AgentId::new()).child(AgentId::new());
    let policy = Nest { seen: Seen::default(), levels: 1 };
    let result = harness
        .spawn(agent(policy))
        .prompt("")
        .child_of(deep)
        .under(&CancelScope::new())
        .execute()
        .await;
    assert!(matches!(result, Err(Error::BudgetExceeded(_))), "got: {:?}", result.err());
    assert_eq!(seen.lock().unwrap()[0].1, 3);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_restores_the_lineage_of_a_sub_agent() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let seen = Seen::default();
    let policy = Nest { seen: seen.clone(), levels: 2 };
    harness.spawn(agent(policy)).prompt("").execute().await.unwrap().join().await.unwrap();
    let (child, child_lineage, depth) = seen.lock().unwrap()[1].clone();
    assert_eq!(depth, 2);

    let resumed_seen = Seen::default();
    let policy = Nest { seen: resumed_seen.clone(), levels: 1 };
    let resumed = harness.spawn(agent(policy)).resume_from(child).execute().await.unwrap();
    resumed.join().await.unwrap();

    assert_eq!(*resumed_seen.lock().unwrap(), vec![(child, child_lineage.clone(), 2)]);
    assert_eq!(
        spawned_lineages(&journal, child),
        vec![(child_lineage.clone(), false), (child_lineage, true)]
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_restores_the_lineage_of_a_child_of_spawn() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let lineage = Lineage::new(vec![AgentId::new(), AgentId::new()]);
    let policy = Nest { seen: Seen::default(), levels: 1 };
    let first = harness
        .spawn(agent(policy))
        .prompt("")
        .child_of(lineage.clone())
        .under(&CancelScope::new())
        .execute()
        .await
        .unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let seen = Seen::default();
    let policy = Nest { seen: seen.clone(), levels: 2 };
    harness.spawn(agent(policy)).resume_from(id).execute().await.unwrap().join().await.unwrap();
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0], (id, lineage.clone(), 3));
    assert_eq!(seen[1].1, lineage.child(id));
    assert_eq!(seen[1].2, 4);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_scope_cancels_the_agent_under_it_and_its_local_children() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let scope = CancelScope::new();
    let causes = Causes::default();
    let policy = AwaitCancel { child: true, causes: causes.clone() };
    let handle = harness.spawn(agent(policy)).prompt("").under(&scope).execute().await.unwrap();
    let id = handle.id();
    scope.cancel();

    let result = tokio::time::timeout(Duration::from_secs(3), handle.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "got: {result:?}");
    let causes = causes.lock().unwrap().clone();
    assert_eq!(causes.len(), 2, "the local child was cancelled too: {causes:?}");
    assert!(causes.iter().all(|(_, cause)| *cause == Some(CancelCause::Cancelled)), "{causes:?}");
    harness.shutdown().await;
    assert_eq!(finish_error(&journal, id).as_deref(), Some("cancelled"));
    assert_eq!(finish_error(&journal, causes[0].0).as_deref(), Some("cancelled"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_under_a_scope_is_cancelled_with_it() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal).build();
    let policy = Nest { seen: Seen::default(), levels: 1 };
    let first = harness.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let scope = CancelScope::new();
    let policy = AwaitCancel { child: false, causes: Causes::default() };
    let resumed =
        harness.spawn(agent(policy)).resume_from(id).under(&scope).execute().await.unwrap();
    scope.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), resumed.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_stops_an_agent_under_an_unrelated_scope() {
    let harness = Harness::builder().build();
    let causes = Causes::default();
    let policy = AwaitCancel { child: false, causes: causes.clone() };
    let scope = CancelScope::new();
    let handle = harness.spawn(agent(policy)).prompt("").under(&scope).execute().await.unwrap();
    let id = handle.id();

    tokio::time::timeout(Duration::from_secs(3), harness.shutdown())
        .await
        .expect("shutdown must stop the agent and return");
    assert_eq!(*causes.lock().unwrap(), vec![(id, Some(CancelCause::ShutDown))]);
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));
    assert!(!scope.is_cancelled());
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_is_journaled_as_shut_down_and_a_cancel_as_cancelled() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let causes = Causes::default();
    let policy = AwaitCancel { child: true, causes: causes.clone() };
    let cancelled = harness.spawn(agent(policy.clone())).prompt("").execute().await.unwrap();
    let cancelled_id = cancelled.id();
    let stopped = harness.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let stopped_id = stopped.id();
    let spawned =
        || journal.records().iter().filter(|r| r.event.as_any().is::<AgentSpawned>()).count();
    tokio::time::timeout(Duration::from_secs(3), async {
        while spawned() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both agents spawn their children");

    // Cancel, then shut down at once: the cancel was first, so it is the cause.
    cancelled.cancel();
    harness.shutdown().await;

    let causes = causes.lock().unwrap().clone();
    let cause_of = |id| causes.iter().find(|(a, _)| *a == id).unwrap().1;
    assert_eq!(cause_of(cancelled_id), Some(CancelCause::Cancelled));
    assert_eq!(cause_of(stopped_id), Some(CancelCause::ShutDown));
    assert_eq!(finish_error(&journal, cancelled_id).as_deref(), Some("cancelled"));
    assert_eq!(finish_error(&journal, stopped_id).as_deref(), Some("the harness is shut down"));

    let children: Vec<_> =
        causes.iter().filter(|(a, _)| ![cancelled_id, stopped_id].contains(a)).collect();
    assert_eq!(children.len(), 2);
    for (child, cause) in children {
        let parent_cancelled = journal
            .events_of(*child)
            .iter()
            .filter_map(|e| e.as_any().downcast_ref::<AgentSpawned>())
            .any(|s| s.lineage.parent() == Some(cancelled_id));
        let expected =
            if parent_cancelled { CancelCause::Cancelled } else { CancelCause::ShutDown };
        assert_eq!(*cause, Some(expected), "child {child}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_test_cx_cancels_only_it_and_its_sub_agents() {
    let harness = Harness::builder().build();
    let causes = Causes::default();
    let bystander = AwaitCancel { child: false, causes: causes.clone() };
    let bystander = harness.spawn(agent(bystander)).prompt("").execute().await.unwrap();
    let cx = Cx::for_test(&harness);
    let child = AwaitCancel { child: false, causes: causes.clone() };
    let child = cx.spawn(agent(child)).prompt("").execute().await.unwrap();

    cx.cancel();
    assert_eq!(cx.cancel_cause(), Some(CancelCause::Cancelled));
    assert!(matches!(child.join().await, Err(Error::Cancelled)));
    assert_eq!(causes.lock().unwrap().len(), 1, "the bystander is still running");
    harness.shutdown().await;
    assert!(matches!(bystander.join().await, Err(Error::ShutDown)));
}

#[tokio::test(flavor = "multi_thread")]
async fn child_of_requires_under_and_excludes_resume() {
    let harness = Harness::builder().journal(MemoryJournal::new()).build();
    let lineage = Lineage::root().child(AgentId::new());
    let nest = || agent(Nest { seen: Seen::default(), levels: 1 });

    let result = harness.spawn(nest()).prompt("").child_of(lineage.clone()).execute().await;
    assert!(matches!(result, Err(Error::InvalidSpawn(_))), "got: {:?}", result.err());

    let first = harness.spawn(nest()).prompt("").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();
    let result = harness
        .spawn(nest())
        .resume_from(id)
        .child_of(lineage)
        .under(&CancelScope::new())
        .execute()
        .await;
    assert!(matches!(result, Err(Error::InvalidSpawn(_))), "got: {:?}", result.err());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reserve_fails_for_a_routed_id() {
    let network = Network::new();
    let a = Harness::builder().router(network.node()).build();
    let b = Harness::builder().router(network.node()).build();
    let id = AgentId::new();
    let mailbox = a.reserve(id).unwrap();
    assert_eq!(mailbox.id(), id);

    let err = b.reserve(id).unwrap_err();
    assert!(matches!(err, Error::DuplicateAgent(got) if got == id), "got: {err:?}");
    let err = a.reserve(id).unwrap_err();
    assert!(matches!(err, Error::DuplicateAgent(got) if got == id), "got: {err:?}");
    drop(mailbox);
    assert!(b.reserve(id).is_ok(), "a dropped reservation frees the id");
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_spawn_on_a_reserved_id_with_history_fails() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let nest = || agent(Nest { seen: Seen::default(), levels: 1 });
    let first = harness.spawn(nest()).prompt("").execute().await.unwrap();
    let used = first.id();
    first.join().await.unwrap();
    let records = journal.records().len();

    let mailbox = harness.reserve(used).unwrap();
    let result = harness.spawn(nest()).prompt("").inbox(mailbox).execute().await;
    assert!(matches!(result, Err(Error::InvalidSpawn(_))), "got: {:?}", result.err());
    assert_eq!(journal.records().len(), records, "nothing is journaled for the refused spawn");

    let fresh = AgentId::new();
    let mailbox = harness.reserve(fresh).unwrap();
    let handle = harness.spawn(nest()).prompt("").inbox(mailbox).execute().await.unwrap();
    assert_eq!(handle.id(), fresh);
    handle.join().await.unwrap();
    harness.shutdown().await;
}

/// Waits for its token, then swallows the cancel and succeeds.
struct SwallowCancel;

#[async_trait]
impl Policy for SwallowCancel {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        Ok(Arc::new(Message::assistant("")))
    }
}

fn finish_cause(journal: &MemoryJournal, id: AgentId) -> Option<CancelCause> {
    journal
        .events_of(id)
        .iter()
        .find_map(|e| e.as_any().downcast_ref::<AgentFinished>())
        .expect("AgentFinished is journaled")
        .cancel_cause
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_finished_records_the_cancel_cause_whatever_the_policy_returned() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();

    let normal = agent(Nest { seen: Seen::default(), levels: 1 });
    let normal = harness.spawn(normal).prompt("").execute().await.unwrap();
    let normal_id = normal.id();
    normal.join().await.unwrap();

    let swallowed = harness.spawn(agent(SwallowCancel)).prompt("").execute().await.unwrap();
    let swallowed_id = swallowed.id();
    swallowed.cancel();
    assert!(swallowed.join().await.is_ok(), "the policy swallowed the cancel");

    let stopped = harness.spawn(agent(SwallowCancel)).prompt("").execute().await.unwrap();
    let stopped_id = stopped.id();
    harness.shutdown().await;
    assert!(stopped.join().await.is_ok());

    assert_eq!(finish_cause(&journal, normal_id), None);
    assert_eq!(finish_cause(&journal, swallowed_id), Some(CancelCause::Cancelled));
    assert_eq!(finish_cause(&journal, stopped_id), Some(CancelCause::ShutDown));
    assert_eq!(finish_error(&journal, swallowed_id), None);
}
