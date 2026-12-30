//! A waker that runs its task on the spot, on a token that `Cx::cancel_token` gave out.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Wake;
use std::task::Waker;

use common::Gate;
use common::SOON;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::future::BoxFuture;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::NoopJournal;

/// A task that whoever wakes it polls.
struct Inline(Mutex<Option<BoxFuture<'static, ()>>>);

impl Wake for Inline {
    fn wake(self: Arc<Self>) {
        let mut future = self.0.lock().unwrap();
        let waker = Waker::from(self.clone());
        let polled = future.as_mut().map(|f| f.poll_unpin(&mut Context::from_waker(&waker)));
        if polled.is_some_and(|poll| poll.is_ready()) {
            *future = None;
        }
    }
}

/// docs/spec.md: "Wakers, futures and the drops of users' values run with no lock of core's held,
/// so they may call back into any agent." `Cx::cancel_token` asks of a waker only that it not
/// panic.
#[test]
fn a_task_run_by_its_waker_may_drop_another_cancel_token() {
    common::on_a_thread("cancelling", || {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let harness = Harness::builder(Arc::new(NoopJournal)).build();
            let started = Gate::new();
            let starts = started.clone();
            let runs = policy(move |session| {
                let starts = starts.clone();
                async move {
                    let cx = session.cx().clone();
                    let task = async move {
                        let _for_a_helper = cx.cancel_token();
                        cx.cancel_token().cancelled().await;
                    };
                    Arc::new(Inline(Mutex::new(Some(task.boxed())))).wake();
                    starts.hold().await;
                    session.recv().await.map(|_| unreachable!("nobody sends"))
                }
                .boxed()
            });
            let handle = harness.spawn(Agent::new(provider([]), runs)).execute().await.unwrap();
            started.reached().await;
            started.open();
            handle.cancel();
            let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
            assert!(matches!(joined, Err(Error::Cancelled)));
        });
    });
}
