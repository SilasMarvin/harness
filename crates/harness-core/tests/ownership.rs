mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::ToolLoop;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentHandle;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Session;
use harness_core::Spawn;
use harness_core::SpawnReq;
use harness_core::Tool;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Notify;

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), future).await.expect("fixture timed out")
}

struct AwaitCancel(Arc<Notify>);

#[async_trait]
impl Policy for AwaitCancel {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        self.0.notify_one();
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

fn waiting(started: Arc<Notify>) -> Agent {
    Agent::new(ScriptedProvider::new([]), Arc::new(AwaitCancel(started)))
}

#[tokio::test]
async fn lease_cancels_and_waits_after_the_detachable_handle_is_dropped() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let started = Arc::new(Notify::new());
    let handle = harness.spawn(waiting(started.clone())).execute().await.unwrap();
    let id = handle.id();
    let mut lease = handle.lease();
    bounded(started.notified()).await;
    drop(handle);
    lease.cancel();
    assert!(matches!(bounded(lease.wait()).await, Err(Error::Cancelled)));
    assert!(journal.events_of(id).iter().any(|e| e.as_any().is::<AgentFinished>()));
    bounded(harness.shutdown()).await;
}

struct PauseAfterSpawn {
    returned: Arc<Notify>,
}

#[async_trait]
impl Middleware<Spawn> for PauseAfterSpawn {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let handle = next.run(req).await?;
        self.returned.notify_one();
        std::future::pending::<()>().await;
        Ok(handle)
    }
}

#[tokio::test]
async fn ownership_survives_cancellation_after_terminal_before_spawn_returns() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let returned = Arc::new(Notify::new());
    let (cx, owner) = Cx::for_test(&harness).with_owned_agents(2);
    let child = waiting(Arc::new(Notify::new()))
        .layer_spawn(Arc::new(PauseAfterSpawn { returned: returned.clone() }));
    let task = tokio::spawn(async move { cx.spawn(child).execute().await });
    bounded(returned.notified()).await;
    task.abort();
    assert!(task.await.err().unwrap().is_cancelled());
    let results =
        tokio::time::timeout(Duration::from_secs(2), owner.cancel_and_wait()).await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(&results[0], Err(Error::Cancelled)));
    let finished =
        journal.records().iter().filter(|r| r.event.as_any().is::<AgentFinished>()).count();
    assert_eq!(finished, 1);
    bounded(harness.shutdown()).await;
}

#[tokio::test]
async fn ownership_rejects_over_capacity_and_closed_spawns() {
    let harness = Harness::builder().build();
    let (cx, owner) = Cx::for_test(&harness).with_owned_agents(1);
    let first = cx.spawn(waiting(Arc::new(Notify::new()))).execute().await.unwrap();
    let error = cx.spawn(waiting(Arc::new(Notify::new()))).execute().await.err().unwrap();
    assert!(error.to_string().contains("owned agent count"));
    let results = bounded(owner.cancel_and_wait()).await;
    assert_eq!(results.len(), 1);
    assert!(matches!(&results[0], Err(Error::Cancelled)));
    assert!(matches!(
        cx.spawn(waiting(Arc::new(Notify::new()))).execute().await,
        Err(Error::Cancelled)
    ));
    drop(first);
    bounded(harness.shutdown()).await;
}

#[tokio::test]
async fn detached_spawn_is_explicitly_outside_invocation_ownership() {
    let harness = Harness::builder().build();
    let (cx, owner) = Cx::for_test(&harness).with_owned_agents(0);
    let started = Arc::new(Notify::new());
    let mut handle = cx.spawn(waiting(started.clone())).detached().execute().await.unwrap();
    bounded(started.notified()).await;
    assert!(bounded(owner.cancel_and_wait()).await.is_empty());
    assert!(tokio::time::timeout(Duration::from_millis(10), handle.join()).await.is_err());
    handle.cancel();
    assert!(matches!(bounded(handle.join()).await, Err(Error::Cancelled)));
    bounded(harness.shutdown()).await;
}

#[tokio::test]
async fn ownership_returns_journal_failure_during_child_cleanup() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let (cx, owner) = Cx::for_test(&harness).with_owned_agents(1);
    let handle = cx.spawn(waiting(Arc::new(Notify::new()))).execute().await.unwrap();
    journal.fail_after(0);
    let results = bounded(owner.cancel_and_wait()).await;
    assert_eq!(results.len(), 1);
    assert!(matches!(&results[0], Err(Error::Journal(_))));
    drop(handle);
    bounded(harness.shutdown()).await;
}

#[tokio::test]
async fn shutdown_cause_survives_invocation_cleanup() {
    let harness = Harness::builder().build();
    let (cx, owner) = Cx::for_test(&harness).with_owned_agents(1);
    let handle = cx.spawn(waiting(Arc::new(Notify::new()))).execute().await.unwrap();
    let (_, results) =
        bounded(async { tokio::join!(biased; harness.shutdown(), owner.cancel_and_wait()) }).await;
    assert_eq!(results.len(), 1);
    assert!(matches!(&results[0], Err(Error::ShutDown)));
    drop(handle);
}

struct DelayedFinish {
    inner: Arc<MemoryJournal>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl Journal for DelayedFinish {
    async fn append(&self, events: &[Arc<dyn harness_core::Event>]) -> Result<()> {
        if events.iter().any(|e| e.as_any().is::<AgentFinished>()) {
            self.entered.notify_one();
            self.release.notified().await;
            return Err(Error::Journal("delayed finish failure".into()));
        }
        self.inner.append(events).await
    }
    fn load(
        &self,
        agent: harness_core::AgentId,
    ) -> futures::stream::BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }
    fn agents(&self) -> futures::stream::BoxStream<'static, Result<harness_core::AgentId>> {
        self.inner.agents()
    }
}

struct ReleaseFinish(Arc<DelayedFinish>);
impl Drop for ReleaseFinish {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

#[tokio::test]
async fn cancelled_cleanup_is_repeatable_and_concurrent_waiters_keep_delayed_fatal_errors() {
    let journal = Arc::new(DelayedFinish {
        inner: MemoryJournal::new(),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let _release = ReleaseFinish(journal.clone());
    let harness = Harness::builder().journal(journal.clone()).build();
    let (cx, owner) = Cx::for_test(&harness).with_owned_agents(1);
    let handle = cx.spawn(waiting(Arc::new(Notify::new()))).execute().await.unwrap();
    let first_owner = owner.clone();
    let first = tokio::spawn(async move { bounded(first_owner.cancel_and_wait()).await });
    tokio::time::timeout(Duration::from_secs(2), journal.entered.notified()).await.unwrap();
    first.abort();
    assert!(first.await.err().unwrap().is_cancelled());
    let mut retry = Box::pin(owner.cancel_and_wait());
    let mut concurrent = Box::pin(owner.cancel_and_wait());
    assert!(futures::poll!(&mut retry).is_pending());
    assert!(futures::poll!(&mut concurrent).is_pending());
    journal.release.notify_one();
    let (a, b) =
        tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(retry, concurrent) })
            .await
            .unwrap();
    let repeated =
        tokio::time::timeout(Duration::from_secs(2), owner.cancel_and_wait()).await.unwrap();
    for results in [a, b, repeated] {
        assert_eq!(results.len(), 1);
        assert!(
            matches!(&results[0], Err(Error::Journal(message)) if message.contains("delayed finish failure"))
        );
    }
    drop(handle);
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await.unwrap();
}

struct SpawnDescendant {
    child_started: Arc<Notify>,
    parent_started: Arc<Notify>,
}
#[async_trait]
impl Policy for SpawnDescendant {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let child = session.cx().spawn(waiting(self.child_started.clone())).execute().await?;
        drop(child);
        self.parent_started.notify_one();
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

#[tokio::test]
async fn ownership_inherits_to_non_detached_descendants_and_settles_every_lease() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let (cx, owner) = Cx::for_test(&harness).with_owned_agents(2);
    let child_started = Arc::new(Notify::new());
    let parent_started = Arc::new(Notify::new());
    let parent = Agent::new(
        ScriptedProvider::new([]),
        Arc::new(SpawnDescendant {
            child_started: child_started.clone(),
            parent_started: parent_started.clone(),
        }),
    );
    let handle = cx.spawn(parent).execute().await.unwrap();
    bounded(parent_started.notified()).await;
    bounded(child_started.notified()).await;
    drop(handle);
    let results = bounded(owner.cancel_and_wait()).await;
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| matches!(result, Err(Error::Cancelled))));
    assert_eq!(
        journal
            .records()
            .iter()
            .filter(|record| record.event.as_any().is::<AgentFinished>())
            .count(),
        2
    );
    bounded(harness.shutdown()).await;
}

#[tokio::test]
async fn nested_scopes_share_ancestor_capacity_and_cleanup() {
    let harness = Harness::builder().build();
    let (cx, parent) = Cx::for_test(&harness).with_owned_agents(1);
    let (nested, child) = cx.clone().with_owned_agents(2);
    let handle = nested.spawn(waiting(Arc::new(Notify::new()))).execute().await.unwrap();
    let error = cx.spawn(waiting(Arc::new(Notify::new()))).execute().await.err().unwrap();
    assert!(error.to_string().contains("owned agent count"));
    let error = nested.spawn(waiting(Arc::new(Notify::new()))).execute().await.err().unwrap();
    assert!(error.to_string().contains("owned agent count"));
    let results = bounded(parent.cancel_and_wait()).await;
    assert_eq!(results.len(), 1);
    assert!(matches!(&results[0], Err(Error::Cancelled)));
    let results = bounded(child.cancel_and_wait()).await;
    assert_eq!(results.len(), 1);
    assert!(matches!(&results[0], Err(Error::Cancelled)));
    drop(handle);
    bounded(harness.shutdown()).await;
}

struct HeldCancellation {
    cancelled: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Policy for HeldCancellation {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        self.cancelled.notify_one();
        self.release.notified().await;
        Err(Error::Cancelled)
    }
}

struct ScopedSpawn(Agent);

#[async_trait]
impl Tool for ScopedSpawn {
    fn name(&self) -> &str {
        "scoped_spawn"
    }
    fn description(&self) -> &str {
        "Spawn an owned child."
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, _input: Value, cx: Cx) -> Result<Content> {
        let (cx, _owner) = cx.with_owned_agents(1);
        cx.spawn(self.0.clone()).execute().await?;
        Ok(text_content("spawned"))
    }
}

struct ReleaseChild(Arc<Notify>);

impl Drop for ReleaseChild {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[tokio::test]
async fn dispatch_settles_scoped_children_after_aborting_a_custom_tool_call() {
    let journal = MemoryJournal::new();
    let harness = Harness::builder().journal(journal.clone()).build();
    let returned = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _release = ReleaseChild(release.clone());
    let child = Agent::new(
        ScriptedProvider::new([]),
        Arc::new(HeldCancellation { cancelled: cancelled.clone(), release: release.clone() }),
    )
    .layer_spawn(Arc::new(PauseAfterSpawn { returned: returned.clone() }));
    let parent = Agent::new(
        ScriptedProvider::new([Step::tool_call("spawn", "scoped_spawn", json!({}))]),
        Arc::new(ToolLoop),
    )
    .tool(Arc::new(ScopedSpawn(child)));
    let mut handle = harness.spawn(parent).prompt("go").execute().await.unwrap();
    bounded(returned.notified()).await;
    handle.cancel();
    bounded(cancelled.notified()).await;
    assert!(tokio::time::timeout(Duration::from_millis(25), handle.join()).await.is_err());
    release.notify_one();
    assert!(matches!(bounded(handle.join()).await, Err(Error::Cancelled)));
    let finished = journal
        .records()
        .iter()
        .filter_map(|record| record.event.as_any().downcast_ref::<AgentFinished>())
        .map(|event| event.agent)
        .collect::<Vec<_>>();
    assert_eq!(finished.len(), 2);
    assert_ne!(finished[0], handle.id());
    assert_eq!(finished[1], handle.id());
    bounded(harness.shutdown()).await;
}

struct FailChildFinish {
    inner: Arc<MemoryJournal>,
    child: std::sync::Mutex<Option<harness_core::AgentId>>,
}

#[async_trait]
impl Journal for FailChildFinish {
    async fn append(&self, events: &[Arc<dyn harness_core::Event>]) -> Result<()> {
        let child = *self.child.lock().unwrap();
        if events.iter().any(|event| {
            event
                .as_any()
                .downcast_ref::<AgentFinished>()
                .is_some_and(|finished| Some(finished.agent) == child)
        }) {
            return Err(Error::Journal("second child finish failed".into()));
        }
        self.inner.append(events).await
    }

    fn load(
        &self,
        agent: harness_core::AgentId,
    ) -> futures::stream::BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }

    fn agents(&self) -> futures::stream::BoxStream<'static, Result<harness_core::AgentId>> {
        self.inner.agents()
    }
}

struct TwoOwnedChildren {
    journal: Arc<FailChildFinish>,
    ready: Arc<Notify>,
    separate_scopes: bool,
}

#[async_trait]
impl Tool for TwoOwnedChildren {
    fn name(&self) -> &str {
        "two_children"
    }
    fn description(&self) -> &str {
        "Spawn two children and wait for shutdown."
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, _input: Value, cx: Cx) -> Result<Content> {
        let (first, _owner) = cx.clone().with_owned_agents(2);
        first.spawn(waiting(Arc::new(Notify::new()))).execute().await?;
        let second = if self.separate_scopes { cx.with_owned_agents(1).0 } else { first };
        let child = second.spawn(waiting(Arc::new(Notify::new()))).execute().await?;
        *self.journal.child.lock().unwrap() = Some(child.id());
        self.ready.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn dispatch_preserves_later_child_journal_failure_over_shutdown() {
    for separate_scopes in [false, true] {
        let journal = Arc::new(FailChildFinish {
            inner: MemoryJournal::new(),
            child: std::sync::Mutex::new(None),
        });
        let ready = Arc::new(Notify::new());
        let harness = Harness::builder().journal(journal.clone()).build();
        let provider = ScriptedProvider::new([
            Step::tool_call("children", "two_children", json!({})),
            Step::text("must not continue"),
        ]);
        let parent =
            Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(TwoOwnedChildren {
                journal: journal.clone(),
                ready: ready.clone(),
                separate_scopes,
            }));
        let mut handle = harness.spawn(parent).prompt("go").execute().await.unwrap();
        bounded(ready.notified()).await;
        bounded(harness.shutdown()).await;
        let error = bounded(handle.join()).await.unwrap_err();
        assert!(
            matches!(&error, Error::Journal(message) if message.contains("second child finish failed")),
            "a later durable failure must survive earlier shutdown: {error}"
        );
        assert_eq!(provider.calls(), 1);
        let records = journal.inner.records();
        let finished = records
            .iter()
            .filter_map(|record| record.event.as_any().downcast_ref::<AgentFinished>())
            .find(|finished| finished.agent == handle.id())
            .unwrap();
        assert!(finished.error.as_ref().unwrap().contains("second child finish failed"));
    }
}
