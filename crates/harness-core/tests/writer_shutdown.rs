use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Session;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use serde_json::Value;
use tokio::sync::Notify;

struct GatedJournal {
    inner: Arc<MemoryJournal>,
    armed: AtomicBool,
    fail: bool,
    panic: AtomicBool,
    entered: Notify,
    release: Notify,
}

struct ReleaseOnDrop(Arc<GatedJournal>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

async fn entered(journal: &GatedJournal) {
    tokio::time::timeout(Duration::from_secs(2), journal.entered.notified())
        .await
        .expect("append did not enter its gate");
}

impl GatedJournal {
    fn new(armed: bool, fail: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MemoryJournal::new()),
            armed: AtomicBool::new(armed),
            fail,
            panic: AtomicBool::new(false),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}

#[async_trait]
impl Journal for GatedJournal {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return self.inner.append(events).await;
        }
        if !self.fail {
            self.inner.append(events).await?;
        }
        self.entered.notify_one();
        self.release.notified().await;
        assert!(!self.panic.load(Ordering::SeqCst), "gated append panicked");
        if self.fail { Err(Error::Journal("gated append failed".into())) } else { Ok(()) }
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        self.inner.load(agent)
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        self.inner.agents()
    }
}

/// Asserts that the durable events `events` yields until it ends are exactly the journal's.
async fn assert_observed_matches_journal(journal: &GatedJournal, events: Events) {
    let observed = events
        .collect::<Vec<_>>()
        .await
        .iter()
        .filter(|event| event.is_durable())
        .map(|event| serde_json::to_value(&**event).unwrap())
        .collect::<Vec<Value>>();
    let committed = journal
        .inner
        .records()
        .iter()
        .map(|record| serde_json::to_value(&*record.event).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(observed, committed);
}

struct ImmediatelyDone;

#[async_trait]
impl Policy for ImmediatelyDone {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ImmediatelyDone".into()
    }

    async fn run(&self, _session: &mut Session) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::assistant("done")))
    }
}

async fn canceled_spawn_with_gated_append(fail: bool) {
    let journal = GatedJournal::new(true, fail);
    let _release = ReleaseOnDrop(journal.clone());
    let harness = Arc::new(Harness::builder(journal.clone()).build());
    let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let spawner = harness.clone();
    let spawn = tokio::spawn(async move {
        spawner
            .spawn(Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(ImmediatelyDone)))
            .prompt("seed")
            .execute()
            .await
    });
    entered(&journal).await;
    spawn.abort();
    assert!(spawn.await.err().unwrap().is_cancelled());

    // The spawn's tracker token is gone; only the admitted append may keep shutdown open.
    let mut shutdown = Box::pin(harness.shutdown());
    let before_release = tokio::time::timeout(Duration::from_millis(25), &mut shutdown).await;
    journal.release.notify_one();
    assert!(before_release.is_err(), "shutdown returned while an admitted append was held");
    tokio::time::timeout(Duration::from_secs(2), shutdown).await.unwrap();
    assert_observed_matches_journal(&journal, events).await;
    let records = journal.inner.records();
    // The write may have been made nevertheless, so the agent is finished either way.
    assert!(matches!(&*records.last().unwrap().event, Event::AgentFinished(_)));
    assert_eq!(records.len(), if fail { 1 } else { 3 });
}

#[tokio::test]
async fn shutdown_waits_for_a_canceled_spawn_append_and_delivers_committed_events() {
    canceled_spawn_with_gated_append(false).await;
}

#[tokio::test]
async fn shutdown_waits_for_a_failed_canceled_spawn_append_without_emitting_its_events() {
    canceled_spawn_with_gated_append(true).await;
}

/// Finishes only once released, even after it is cancelled.
struct FinishWhenReleased(Arc<Notify>);

#[async_trait]
impl Policy for FinishWhenReleased {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "FinishWhenReleased".into()
    }

    async fn run(&self, _session: &mut Session) -> Result<Arc<Message>> {
        self.0.notified().await;
        Ok(Arc::new(Message::assistant("done")))
    }
}

#[tokio::test]
async fn cancelled_or_concurrent_shutdown_waiters_wait_for_agents() {
    for cancel_first in [true, false] {
        let release = Arc::new(Notify::new());
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
        let policy = FinishWhenReleased(release.clone());
        harness
            .spawn(Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(policy)))
            .execute()
            .await
            .unwrap();
        let mut first = Box::pin(harness.shutdown());
        assert!(futures::poll!(&mut first).is_pending());
        let first = if cancel_first {
            drop(first);
            None
        } else {
            Some(first)
        };
        let mut second = Box::pin(harness.shutdown());
        let waiting = futures::poll!(&mut second).is_pending();
        release.notify_one();
        assert!(waiting, "every shutdown caller must wait for the agent to finish");
        tokio::time::timeout(Duration::from_secs(2), async {
            if let Some(first) = first {
                tokio::join!(first, second);
            } else {
                second.await;
            }
        })
        .await
        .unwrap();
        let last = events.collect::<Vec<_>>().await.pop().unwrap();
        assert!(matches!(last.as_ref(), Event::AgentFinished(_)), "queued before shutdown returns");
    }
}

struct PushUntilCancel(Arc<GatedJournal>);

#[async_trait]
impl Policy for PushUntilCancel {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PushUntilCancel".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        self.0.armed.store(true, Ordering::SeqCst);
        let cancel = session.cx().cancel_token();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            result = session.push(Message::assistant("committed before cancel")) => {
                result?;
                Ok(Arc::new(Message::assistant("done")))
            }
        }
    }
}

#[tokio::test]
async fn canceled_session_write_and_nested_finish_settle_on_the_closed_tracker() {
    let journal = GatedJournal::new(false, false);
    let _release = ReleaseOnDrop(journal.clone());
    let harness = Harness::builder(journal.clone()).build();
    let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PushUntilCancel(journal.clone())));
    let handle = harness.spawn(agent).execute().await.unwrap();
    entered(&journal).await;
    let mut shutdown = Box::pin(harness.shutdown());
    let before_release = tokio::time::timeout(Duration::from_millis(25), &mut shutdown).await;
    journal.release.notify_one();
    assert!(before_release.is_err());
    tokio::time::timeout(Duration::from_secs(2), shutdown).await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));
    assert_observed_matches_journal(&journal, events).await;
    let records = journal.inner.records();
    assert_eq!(records.len(), 3);
    assert!(matches!(*records[2].event, Event::AgentFinished(_)));
}

#[tokio::test]
async fn failed_session_append_reports_journal_error_and_is_not_observed() {
    let journal = GatedJournal::new(false, true);
    let _release = ReleaseOnDrop(journal.clone());
    let harness = Harness::builder(journal.clone()).build();
    let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent =
        Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PushUntilCancel(journal.clone())));
    let handle = harness.spawn(agent).execute().await.unwrap();
    entered(&journal).await;
    journal.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Journal(_))));
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await.unwrap();
    assert_observed_matches_journal(&journal, events).await;
    assert_eq!(journal.inner.records().len(), 2);
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Marker;

impl harness_core::event::CustomEvent for Marker {
    const KIND: &'static str = "writer_shutdown.marker";
}

struct DropRecord {
    journal: Arc<GatedJournal>,
    abandoned: Arc<Notify>,
    append_after: bool,
}

#[async_trait]
impl Policy for DropRecord {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "DropRecord".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        self.journal.armed.store(true, Ordering::SeqCst);
        let mut record = Box::pin(session.cx().record(&Marker));
        tokio::select! {
            _ = self.journal.entered.notified() => {},
            result = &mut record => panic!("write settled before its gate: {result:?}"),
        }
        drop(record);
        self.abandoned.notify_one();
        if self.append_after {
            session.push(Message::assistant("must not follow a failed record")).await?;
        }
        Ok(Arc::new(Message::assistant("done")))
    }
}

#[tokio::test]
async fn abandoned_custom_write_failure_reaches_later_appends_and_agent_finish() {
    for panic in [false, true] {
        for append_after in [false, true] {
            let journal = GatedJournal::new(false, true);
            journal.panic.store(panic, Ordering::SeqCst);
            let _release = ReleaseOnDrop(journal.clone());
            let abandoned = Arc::new(Notify::new());
            let harness = Harness::builder(journal.clone()).build();
            let events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
            let policy =
                DropRecord { journal: journal.clone(), abandoned: abandoned.clone(), append_after };
            let handle = harness
                .spawn(Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(policy)))
                .execute()
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), abandoned.notified()).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(25), handle.join()).await.is_err());
            journal.release.notify_one();
            let result = tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap();
            harness.shutdown().await;
            assert!(
                matches!(&result, Err(Error::Journal(message)) if message.contains("gated append")),
                "{result:?}"
            );
            assert_observed_matches_journal(&journal, events).await;
            let records = journal.inner.records();
            assert_eq!(records.len(), 2, "failed record must block later history writes");
            let Event::AgentFinished(finished) = &*records[1].event else {
                panic!("{:?}", records[1].event)
            };
            assert!(finished.message.is_none());
            assert!(finished.error.as_ref().is_some_and(|error| error.contains("gated append")));
        }
    }
}
