//! A request returns the reply exactly if the `reply` that sent it succeeded.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;

use common::policy;
use common::provider;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::poll;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Executor;
use harness_core::Harness;
use harness_core::Message;
use harness_core::TokioExecutor;
use harness_core::text_content;
use harness_testing::MemoryJournal;

fn harness() -> Harness {
    Harness::builder(Arc::new(MemoryJournal::new())).build()
}

const SECOND: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn a_reply_and_a_timeout_at_once_agree_on_which_came_first() {
    let harness = harness();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    // Which of two things that are ready a wait takes may be left to chance.
    for _ in 0..30 {
        for reply_first in [true, false] {
            let mut request = asker.request(answerer.id(), text_content("q"), SECOND).boxed();
            assert!(poll!(&mut request).is_pending());
            let asked = answerer.recv().await.unwrap();
            tokio::time::advance(SECOND).await;
            if reply_first {
                answerer.reply(&asked, text_content("a")).unwrap();
                assert_eq!(request.await.unwrap().text(), "a");
            } else {
                assert!(matches!(request.await, Err(Error::TimedOut)));
                assert!(asked.is_withdrawn());
                let reply = answerer.reply(&asked, text_content("a"));
                assert!(matches!(reply, Err(Error::RequestWithdrawn)));
            }
        }
    }
}

type AtTimeout = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// Runs what it holds as a timer ends, before whoever waits for that learns of it.
struct Interposes(Arc<AtTimeout>);

impl Executor for Interposes {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        TokioExecutor.spawn(task);
    }

    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        let at_timeout = self.0.clone();
        std::future::poll_fn(move |_| match at_timeout.lock().unwrap().take() {
            Some(run) => {
                run();
                Poll::Ready(())
            }
            None => Poll::Pending,
        })
        .boxed()
    }
}

#[tokio::test]
async fn a_reply_that_arrives_as_the_timer_ends_is_returned() {
    let at_timeout = Arc::<AtTimeout>::default();
    let executor = Arc::new(Interposes(at_timeout.clone()));
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).executor(executor).build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let mut request = asker.request(answerer.id(), text_content("q"), SECOND).boxed();
    assert!(poll!(&mut request).is_pending());
    let asked = answerer.recv().await.unwrap();
    *at_timeout.lock().unwrap() = Some(Box::new(move || {
        answerer.reply(&asked, text_content("a")).unwrap();
    }));
    assert_eq!(request.await.unwrap().text(), "a");
}

#[tokio::test]
async fn a_reply_and_a_cancel_of_the_requester_at_once_agree_on_which_came_first() {
    for _ in 0..30 {
        for reply_first in [true, false] {
            let harness = harness();
            let answerer = harness.endpoint();
            let to = answerer.id();
            let got = Arc::new(Mutex::new(None));
            let put = got.clone();
            let policy = policy(move |session| {
                let put = put.clone();
                async move {
                    let reply = session.cx().request(to, text_content("q"), Duration::MAX).await;
                    *put.lock().unwrap() = Some(reply.map(|reply| reply.text()));
                    Ok(Arc::new(Message::assistant("done")))
                }
                .boxed()
            });
            let agent = Agent::new(provider([]), policy);
            let handle = harness.spawn(agent).execute().await.unwrap();
            let asked = answerer.recv().await.unwrap();
            handle.cancel();
            if reply_first {
                answerer.reply(&asked, text_content("a")).unwrap();
            }
            let _ = handle.join().await;
            let got = got.lock().unwrap().take().unwrap();
            if reply_first {
                assert_eq!(got.unwrap(), "a");
            } else {
                assert!(matches!(got, Err(Error::Cancelled)));
                let reply = answerer.reply(&asked, text_content("a"));
                assert!(matches!(reply, Err(Error::RequestWithdrawn)));
            }
        }
    }
}

#[tokio::test]
async fn a_dropped_request_is_withdrawn() {
    let harness = harness();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let never = asker.request(answerer.id(), text_content("q"), Duration::MAX);
    drop(never);
    assert!(answerer.try_recv().unwrap().is_none(), "it was never polled");

    let mut request = asker.request(answerer.id(), text_content("q"), Duration::MAX).boxed();
    assert!(poll!(&mut request).is_pending());
    drop(request);
    let asked = answerer.recv().await.unwrap();
    assert!(asked.is_withdrawn());
    let reply = answerer.reply(&asked, text_content("a"));
    assert!(matches!(reply, Err(Error::RequestWithdrawn)));
}

#[tokio::test]
async fn a_request_ends_however_its_recipient_does() {
    for end in ["fails", "panics", "cancelled", "shut down", "discards it"] {
        let harness = harness();
        let policy = policy(move |session| {
            async move {
                let asked = session.recv().await?;
                match end {
                    "fails" => Err(Error::Failed("no".into())),
                    "panics" => panic!("no"),
                    "discards it" => {
                        drop(asked);
                        session.recv().await.map(|_| unreachable!())
                    }
                    _ => session.recv().await.map(|_| unreachable!()),
                }
            }
            .boxed()
        });
        let handle = harness.spawn(Agent::new(provider([]), policy)).execute().await.unwrap();
        let endpoint = harness.endpoint();
        let mut request = endpoint.request(handle.id(), text_content("q"), Duration::MAX).boxed();
        assert!(poll!(&mut request).is_pending());
        while harness.live_agents().iter().any(|agent| !agent.waiting_for_input) {
            tokio::task::yield_now().await;
        }
        match end {
            "cancelled" => handle.cancel(),
            "shut down" => harness.shutdown().await,
            _ => {}
        }
        if end == "discards it" {
            tokio::task::yield_now().await;
            handle.cancel();
        }
        let answer = tokio::time::timeout(Duration::from_secs(10), request).await.expect(end);
        assert!(matches!(answer, Err(Error::NoReply(_))), "{end}: {answer:?}");
    }
}

#[tokio::test]
async fn a_request_that_outlives_its_agent_ends_with_it() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let endpoint = harness.endpoint();
    let (to, (sent, received)) = (endpoint.id(), tokio::sync::oneshot::channel());
    let sent = Mutex::new(Some(sent));
    let policy = policy(move |session| {
        let (cx, sent) = (session.cx().clone(), sent.lock().unwrap().take().unwrap());
        async move {
            tokio::spawn(async move {
                let ended = cx.request(to, text_content("hello?"), Duration::MAX).await;
                sent.send(ended.map(|reply| reply.text())).unwrap();
            });
            session.recv().await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), policy)).execute().await.unwrap();
    let request = endpoint.recv().await.unwrap();
    endpoint.send(handle.id(), text_content("finish")).unwrap();
    handle.join().await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), received).await.unwrap().unwrap();
    assert!(matches!(ended, Err(Error::Closed)), "{ended:?}");
    assert!(request.is_withdrawn());
}
