//! Following a journal whose newest records were removed.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::JournalRead;
use harness_core::Record;
use harness_core::Result;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Held records 0 to 2 of an agent that was removed whole since, which `Journal` allows once it has
/// finished: "the highest sequence committed [...] keeps its value when its record is removed".
struct Emptied {
    head: watch::Sender<Result<Option<u64>>>,
    scans: Arc<AtomicUsize>,
}

#[async_trait]
impl Journal for Emptied {
    async fn append(&self, _: &[Arc<Event>]) -> Result<()> {
        Err(Error::Journal("read only".into()))
    }
    fn load(&self, _: AgentId) -> BoxStream<'static, Result<Record>> {
        futures::stream::empty().boxed()
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        futures::stream::empty().boxed()
    }
}

impl JournalRead for Emptied {
    fn scan(&self, _: u64) -> BoxStream<'static, Result<Record>> {
        self.scans.fetch_add(1, SeqCst);
        // As a scan on another thread does, so that the timeout below can fire.
        futures::stream::once(tokio::task::yield_now()).filter_map(async |()| None).boxed()
    }
    fn head(&self) -> watch::Receiver<Result<Option<u64>>> {
        self.head.subscribe()
    }
}

/// `JournalRead::tail` yields "each record as it is committed": while none is, it waits.
#[test]
fn a_tail_waits_for_a_commit_when_the_newest_records_were_removed() {
    let scans = Arc::new(AtomicUsize::new(0));
    let counted = scans.clone();
    common::on_a_thread("tailing", move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let journal = Emptied { head: watch::Sender::new(Ok(Some(2))), scans: counted };
            let mut tail = journal.tail(0, CancellationToken::new());
            let next = tokio::time::timeout(Duration::from_millis(200), tail.next()).await;
            assert!(next.is_err(), "nothing is committed");
        });
    });
    let scans = scans.load(SeqCst);
    assert!(scans <= 2, "it scanned the journal {scans} times in 200 ms while nothing happened");
}
