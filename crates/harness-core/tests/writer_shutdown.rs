use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Observer;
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
            inner: MemoryJournal::new(),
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
    async fn append(&self, events: &[Arc<dyn Event>]) -> Result<()> {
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

#[derive(Default)]
struct Observed(Mutex<Vec<Value>>);

#[async_trait]
impl Observer for Observed {
    async fn observe(&self, event: &dyn Event) {
        if event.durable() {
            self.0.lock().unwrap().push(serde_json::to_value(event).unwrap());
        }
    }
}

fn assert_observed_matches_journal(journal: &GatedJournal, observed: &Observed) {
    let committed = journal
        .inner
        .records()
        .iter()
        .map(|record| serde_json::to_value(&*record.event).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(*observed.0.lock().unwrap(), committed);
}

struct ImmediatelyDone;

#[async_trait]
impl Policy for ImmediatelyDone {
    async fn run(&self, _session: Session) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::assistant("done")))
    }
}

async fn canceled_spawn_with_gated_append(fail: bool) {
    let journal = GatedJournal::new(true, fail);
    let _release = ReleaseOnDrop(journal.clone());
    let observed = Arc::new(Observed::default());
    let harness =
        Arc::new(Harness::builder().journal(journal.clone()).observer(observed.clone()).build());
    let spawner = harness.clone();
    let spawn = tokio::spawn(async move {
        spawner
            .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(ImmediatelyDone)))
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
    assert_observed_matches_journal(&journal, &observed);
    assert_eq!(journal.inner.records().is_empty(), fail);
}

#[tokio::test]
async fn shutdown_waits_for_a_canceled_spawn_append_and_delivers_committed_events() {
    canceled_spawn_with_gated_append(false).await;
}

#[tokio::test]
async fn shutdown_waits_for_a_failed_canceled_spawn_append_without_emitting_events() {
    canceled_spawn_with_gated_append(true).await;
}

#[derive(Default)]
struct GatedFinishObserver {
    entered: Notify,
    release: Notify,
    finished: AtomicBool,
}

#[async_trait]
impl Observer for GatedFinishObserver {
    async fn observe(&self, event: &dyn Event) {
        if event.as_any().is::<harness_core::AgentFinished>() {
            self.entered.notify_one();
            self.release.notified().await;
            self.finished.store(true, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn cancelled_or_concurrent_shutdown_waiters_wait_for_observers() {
    for cancel_first in [true, false] {
        let observer = Arc::new(GatedFinishObserver::default());
        let harness = Harness::builder().observer(observer.clone()).build();
        harness
            .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(ImmediatelyDone)))
            .execute()
            .await
            .unwrap()
            .join()
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), observer.entered.notified()).await.unwrap();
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
        assert!(!observer.finished.load(Ordering::SeqCst));
        observer.release.notify_one();
        assert!(waiting, "every shutdown caller must wait for the observer to finish");
        tokio::time::timeout(Duration::from_secs(2), async {
            if let Some(first) = first {
                tokio::join!(first, second);
            } else {
                second.await;
            }
        })
        .await
        .unwrap();
        assert!(observer.finished.load(Ordering::SeqCst));
    }
}

struct PushUntilCancel(Arc<GatedJournal>);

#[async_trait]
impl Policy for PushUntilCancel {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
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
    let observed = Arc::new(Observed::default());
    let harness = Harness::builder().journal(journal.clone()).observer(observed.clone()).build();
    let agent = Agent::new(ScriptedProvider::new([]), Arc::new(PushUntilCancel(journal.clone())));
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    entered(&journal).await;
    let mut shutdown = Box::pin(harness.shutdown());
    let before_release = tokio::time::timeout(Duration::from_millis(25), &mut shutdown).await;
    journal.release.notify_one();
    assert!(before_release.is_err());
    tokio::time::timeout(Duration::from_secs(2), shutdown).await.unwrap();
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));
    assert_observed_matches_journal(&journal, &observed);
    let records = journal.inner.records();
    assert_eq!(records.len(), 3);
    assert!(records[2].event.as_any().is::<harness_core::AgentFinished>());
}

#[tokio::test]
async fn failed_session_append_reports_journal_error_and_is_not_observed() {
    let journal = GatedJournal::new(false, true);
    let _release = ReleaseOnDrop(journal.clone());
    let observed = Arc::new(Observed::default());
    let harness = Harness::builder().journal(journal.clone()).observer(observed.clone()).build();
    let agent = Agent::new(ScriptedProvider::new([]), Arc::new(PushUntilCancel(journal.clone())));
    let mut handle = harness.spawn(agent).execute().await.unwrap();
    entered(&journal).await;
    journal.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), handle.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Journal(_))));
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await.unwrap();
    assert_observed_matches_journal(&journal, &observed);
    assert_eq!(journal.inner.records().len(), 2);
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CustomRecord(AgentId);

#[typetag::serde(name = "writer_custom_record")]
impl Event for CustomRecord {
    fn agent(&self) -> Option<AgentId> {
        Some(self.0)
    }
    fn durable(&self) -> bool {
        true
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct DropRecord {
    journal: Arc<GatedJournal>,
    abandoned: Arc<Notify>,
    append_after: bool,
}

#[async_trait]
impl Policy for DropRecord {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        self.journal.armed.store(true, Ordering::SeqCst);
        let mut record = Box::pin(session.cx().record(CustomRecord(session.cx().agent_id())));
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
            let observed = Arc::new(Observed::default());
            let abandoned = Arc::new(Notify::new());
            let harness =
                Harness::builder().journal(journal.clone()).observer(observed.clone()).build();
            let policy =
                DropRecord { journal: journal.clone(), abandoned: abandoned.clone(), append_after };
            let mut handle = harness
                .spawn(Agent::new(ScriptedProvider::new([]), Arc::new(policy)))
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
            assert_observed_matches_journal(&journal, &observed);
            let records = journal.inner.records();
            assert_eq!(records.len(), 2, "failed record must block later history writes");
            let finished =
                records[1].event.as_any().downcast_ref::<harness_core::AgentFinished>().unwrap();
            assert!(finished.message.is_none());
            assert!(finished.error.as_ref().is_some_and(|error| error.contains("gated append")));
        }
    }
}
