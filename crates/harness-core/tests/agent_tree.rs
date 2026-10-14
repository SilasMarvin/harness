//! The agent tree: lineage and depth for sub-agents and resumed agents, and telling shutdown
//! from cancel.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::Spawn;
use harness_core::SpawnReq;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;

type Seen = Arc<Mutex<Vec<(AgentId, Lineage, u32)>>>;

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(policy))
}

/// Records its id, lineage, and depth, then spawns a local child with the same policy until
/// `levels` agents deep, and joins it.
#[derive(Clone)]
struct Nest {
    seen: Seen,
    levels: u32,
}

#[async_trait]
impl Policy for Nest {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Nest".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        self.seen.lock().unwrap().push((cx.agent_id(), cx.lineage().clone(), cx.lineage().depth()));
        if self.levels > 1 {
            let child = Nest { seen: self.seen.clone(), levels: self.levels - 1 };
            cx.spawn(agent(child), Lifetime::Agent).prompt("").execute().await?.join().await?;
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "AwaitCancel".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let cx = session.cx().clone();
        let child = match self.child {
            true => {
                let policy = AwaitCancel { child: false, causes: self.causes.clone() };
                Some(cx.spawn(agent(policy), Lifetime::Agent).prompt("").execute().await?)
            }
            false => None,
        };
        cx.cancel_token().cancelled().await;
        if let Some(mut child) = child {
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
        .find_map(|e| match e.as_ref() {
            Event::AgentFinished(e) => Some(e),
            _ => None,
        })
        .expect("AgentFinished is journaled")
        .error
        .clone()
}

type Depths = Arc<Mutex<Vec<(Option<AgentId>, u32)>>>;

/// Records the lineage every spawn reports and rejects spawns deeper than `max`.
struct MaxDepth {
    max: u32,
    seen: Depths,
}

#[async_trait]
impl Middleware<Spawn> for MaxDepth {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let depth = req.lineage().depth();
        self.seen.lock().unwrap().push((req.lineage().parent(), depth));
        if depth > self.max {
            return Err(Error::BudgetExceeded { limit: "depth".into(), max: 0, spent: 0 });
        }
        next.run(req).await
    }
}

fn spawned_lineages(journal: &MemoryJournal, id: AgentId) -> Vec<(Lineage, bool)> {
    journal
        .events_of(id)
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::AgentSpawned(e) => Some(e),
            _ => None,
        })
        .map(|s| (s.lineage.clone(), s.resumed))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn local_children_and_grandchildren_carry_their_lineage() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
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
async fn spawn_middleware_sees_each_sub_agents_depth_and_can_reject_it() {
    let depths = Depths::default();
    let harness = Harness::builder(Arc::new(NoopJournal))
        .layer_spawn(Arc::new(MaxDepth { max: 3, seen: depths.clone() }))
        .build();
    let seen = Seen::default();
    let policy = Nest { seen: seen.clone(), levels: 4 };
    let mut handle = harness.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let err = handle.join().await.unwrap_err();
    assert!(
        matches!(&err, Error::BudgetExceeded { limit, .. } if limit == "depth"),
        "got: {err:?}"
    );

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "the depth-4 agent is rejected: {seen:?}");
    let expected: Vec<_> =
        [(None, 1), (Some(seen[0].0), 2), (Some(seen[1].0), 3), (Some(seen[2].0), 4)].into();
    assert_eq!(*depths.lock().unwrap(), expected);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_restores_the_lineage_of_a_sub_agent() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let seen = Seen::default();
    let policy = Nest { seen: seen.clone(), levels: 2 };
    harness.spawn(agent(policy)).prompt("").execute().await.unwrap().join().await.unwrap();
    let (child, child_lineage, depth) = seen.lock().unwrap()[1].clone();
    assert_eq!(depth, 2);

    let resumed_seen = Seen::default();
    let policy = Nest { seen: resumed_seen.clone(), levels: 2 };
    let mut resumed = harness.resume(child, agent(policy)).execute().await.unwrap();
    resumed.join().await.unwrap();

    let resumed_seen = resumed_seen.lock().unwrap().clone();
    assert_eq!(resumed_seen[0], (child, child_lineage.clone(), 2));
    assert_eq!(resumed_seen[1].1, child_lineage.child(child), "its own sub-agent is at depth 3");
    assert_eq!(resumed_seen[1].2, 3);
    assert_eq!(
        spawned_lineages(&journal, child),
        vec![(child_lineage.clone(), false), (child_lineage, true)]
    );
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_is_journaled_as_shut_down_and_a_cancel_as_cancelled() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let causes = Causes::default();
    let policy = AwaitCancel { child: true, causes: causes.clone() };
    let cancelled = harness.spawn(agent(policy.clone())).prompt("").execute().await.unwrap();
    let cancelled_id = cancelled.id();
    let stopped = harness.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let stopped_id = stopped.id();
    let spawned =
        || journal.records().iter().filter(|r| matches!(*r.event, Event::AgentSpawned(_))).count();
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
            .filter_map(|e| match e.as_ref() {
                Event::AgentSpawned(e) => Some(e),
                _ => None,
            })
            .any(|s| s.lineage.parent() == Some(cancelled_id));
        let expected =
            if parent_cancelled { CancelCause::Cancelled } else { CancelCause::ShutDown };
        assert_eq!(*cause, Some(expected), "child {child}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_test_cx_cancels_only_it_and_its_sub_agents() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let causes = Causes::default();
    let bystander = AwaitCancel { child: false, causes: causes.clone() };
    let mut bystander = harness.spawn(agent(bystander)).prompt("").execute().await.unwrap();
    let cx = Cx::for_test(&harness);
    let child = AwaitCancel { child: false, causes: causes.clone() };
    let mut child = cx.spawn(agent(child), Lifetime::Agent).prompt("").execute().await.unwrap();

    cx.cancel(cx.agent_id()).unwrap();
    assert_eq!(cx.cancel_cause(), Some(CancelCause::Cancelled));
    assert!(matches!(child.join().await, Err(Error::Cancelled)));
    assert_eq!(causes.lock().unwrap().len(), 1, "the bystander is still running");
    harness.shutdown().await;
    assert!(matches!(bystander.join().await, Err(Error::ShutDown)));
}

/// Waits for its token, then swallows the cancel and succeeds.
struct SwallowCancel;

#[async_trait]
impl Policy for SwallowCancel {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SwallowCancel".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        Ok(Arc::new(Message::assistant("")))
    }
}

fn finish_cause(journal: &MemoryJournal, id: AgentId) -> Option<CancelCause> {
    journal
        .events_of(id)
        .iter()
        .find_map(|e| match e.as_ref() {
            Event::AgentFinished(e) => Some(e),
            _ => None,
        })
        .expect("AgentFinished is journaled")
        .cancel_cause
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_finished_records_the_cancel_cause_whatever_the_policy_returned() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();

    let normal = agent(Nest { seen: Seen::default(), levels: 1 });
    let mut normal = harness.spawn(normal).prompt("").execute().await.unwrap();
    let normal_id = normal.id();
    normal.join().await.unwrap();

    let mut swallowed = harness.spawn(agent(SwallowCancel)).prompt("").execute().await.unwrap();
    let swallowed_id = swallowed.id();
    swallowed.cancel();
    assert!(swallowed.join().await.is_ok(), "the policy swallowed the cancel");

    let mut stopped = harness.spawn(agent(SwallowCancel)).prompt("").execute().await.unwrap();
    let stopped_id = stopped.id();
    harness.shutdown().await;
    assert!(stopped.join().await.is_ok());

    assert_eq!(finish_cause(&journal, normal_id), None);
    assert_eq!(finish_cause(&journal, swallowed_id), Some(CancelCause::Cancelled));
    assert_eq!(finish_cause(&journal, stopped_id), Some(CancelCause::ShutDown));
    assert_eq!(finish_error(&journal, swallowed_id), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_sub_agent_is_not_cancelled_with_its_resumed_parent() {
    let journal = Arc::new(MemoryJournal::new());
    let first = Harness::builder(journal.clone()).build();
    let causes = Causes::default();
    let policy = AwaitCancel { child: true, causes: causes.clone() };
    let parent = first.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let parent_id = parent.id();
    tokio::time::timeout(Duration::from_secs(3), async {
        while journal
            .records()
            .iter()
            .filter(|r| matches!(*r.event, Event::AgentSpawned(_)))
            .count()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the parent spawns its child");
    first.shutdown().await;
    let child_id = causes.lock().unwrap().iter().map(|(id, _)| *id).find(|id| *id != parent_id);
    let child_id = child_id.expect("the child stopped");

    let restarted = Harness::builder(journal.clone()).build();
    let causes = Causes::default();
    let waiting = || agent(AwaitCancel { child: false, causes: causes.clone() });
    let mut parent = restarted.resume(parent_id, waiting()).execute().await.unwrap();
    let mut child = restarted.resume(child_id, waiting()).execute().await.unwrap();
    assert_eq!(spawned_lineages(&journal, child_id)[1].0.parent(), Some(parent_id));

    parent.cancel();
    assert!(matches!(parent.join().await, Err(Error::Cancelled)));
    assert_eq!(causes.lock().unwrap().len(), 1, "the resumed child is still running");
    restarted.shutdown().await;
    assert!(matches!(child.join().await, Err(Error::ShutDown)));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_spawned_records_the_policys_name() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let policy = Nest { seen: Seen::default(), levels: 1 };
    let mut handle = harness.spawn(agent(policy)).prompt("").execute().await.unwrap();
    let id = handle.id();
    handle.join().await.unwrap();

    let names: Vec<String> = journal
        .events_of(id)
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::AgentSpawned(e) => Some(e),
            _ => None,
        })
        .map(|s| s.policy.clone())
        .collect();
    assert_eq!(names, vec!["Nest".to_string()]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_are_cancelled_by_id_from_an_endpoint_or_another_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let causes = Causes::default();
    let main = harness.endpoint();
    let waiting = |child| agent(AwaitCancel { child, causes: causes.clone() });

    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let mut parent = harness.spawn(waiting(true)).prompt("").execute().await.unwrap();
    let mut spawned = 0;
    while spawned < 2 {
        if let Event::AgentSpawned(_) = &*events.recv().await.unwrap() {
            spawned += 1;
        }
    }
    main.cancel(parent.id()).unwrap();
    assert!(matches!(parent.join().await, Err(Error::Cancelled)));
    assert_eq!(causes.lock().unwrap().len(), 2, "the parent's sub-agent is cancelled with it");

    let mut target = harness.spawn(waiting(false)).prompt("").execute().await.unwrap();
    let cx = Cx::for_test(&harness);
    cx.cancel(target.id()).unwrap();
    assert!(matches!(target.join().await, Err(Error::Cancelled)));
    assert_eq!(causes.lock().unwrap().last(), Some(&(target.id(), Some(CancelCause::Cancelled))));
    assert_eq!(cx.cancel_cause(), None, "cancelling another agent leaves the caller running");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_id_with_no_running_agent_fails() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let cx = Cx::for_test(&harness);
    let mailbox = harness.mailbox();
    let done = agent(Nest { seen: Seen::default(), levels: 1 });
    let mut finished = harness.spawn(done).prompt("").execute().await.unwrap();
    finished.join().await.unwrap();

    for id in [AgentId::new(), main.id(), mailbox.id(), finished.id()] {
        let err = main.cancel(id).unwrap_err();
        assert!(matches!(err, Error::UnknownAgent(got) if got == id), "got: {err:?}");
        let err = cx.cancel(id).unwrap_err();
        assert!(matches!(err, Error::UnknownAgent(got) if got == id), "got: {err:?}");
    }
    harness.shutdown().await;
}
