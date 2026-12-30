//! A request returns the reply exactly if the `reply` that sent it succeeded.

mod common;

use std::sync::Arc;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;

use common::Fault;
use common::FaultyJournal;
use common::Gate;
use common::policy;
use common::provider;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::poll;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Executor;
use harness_core::Harness;
use harness_core::Message;
use harness_core::TokioExecutor;
use harness_core::text_content;
use harness_testing::MemoryJournal;
use harness_testing::Step;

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

#[tokio::test]
async fn an_agent_that_has_finished_makes_no_request() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let endpoint = harness.endpoint();
    let kept = Arc::new(Mutex::new(None));
    let keep = kept.clone();
    let keeps = policy(move |session| {
        *keep.lock().unwrap() = Some(session.cx().clone());
        async { Ok(Arc::new(Message::assistant("done"))) }.boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), keeps)).execute().await.unwrap();
    handle.join().await.unwrap();
    let cx = kept.lock().unwrap().take().unwrap();
    for to in [endpoint.id(), AgentId::new()] {
        let asked = cx.request(to, text_content("hello?"), Duration::MAX).await;
        assert!(matches!(asked, Err(Error::Closed)), "{asked:?}");
    }
    assert!(endpoint.try_recv().unwrap().is_none(), "nothing was sent");
}

/// Nobody is left who could answer it, though the recipient runs on.
#[tokio::test]
async fn a_request_dropped_unanswered_fails_at_once() {
    let harness = harness();
    let (asker, recipient) = (harness.endpoint(), harness.endpoint());
    for into_content in [false, true] {
        let mut request = asker.request(recipient.id(), text_content("q"), Duration::MAX).boxed();
        assert!(poll!(&mut request).is_pending());
        let asked = recipient.recv().await.unwrap();
        let clone = asked.clone();
        drop(asked);
        assert!(poll!(&mut request).is_pending(), "a clone may still answer it");
        assert!(!clone.is_withdrawn());
        match into_content {
            true => assert_eq!(clone.into_content(), text_content("q")),
            false => drop(clone),
        }
        let Poll::Ready(answer) = poll!(&mut request) else { panic!("it still waits") };
        assert!(matches!(answer, Err(Error::NoReply(id)) if id == recipient.id()), "{answer:?}");
    }
}

/// So the requester may resume the agent once it learns of it.
#[tokio::test]
async fn a_request_an_agent_never_took_fails_once_the_agent_is_over() {
    let memory = Arc::new(MemoryJournal::new());
    let gate = Gate::new();
    let held = gate.clone();
    let journal = FaultyJournal::new(&memory, move |_, events| {
        matches!(&*events[0], Event::AgentFinished(_)).then(|| Fault::Hold(held.clone()))
    });
    let harness = Harness::builder(journal).build();
    let returns = policy(|session| {
        async move {
            session.cx().wait_for_delivery().await?;
            Ok(Arc::new(Message::assistant("done")))
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), returns)).execute().await.unwrap();
    let asker = harness.endpoint();
    let mut request = asker.request(handle.id(), text_content("q"), Duration::MAX).boxed();
    assert!(poll!(&mut request).is_pending());
    gate.reached().await;
    assert!(poll!(&mut request).is_pending(), "its finish is still being journaled");
    gate.open();
    assert!(matches!(request.await, Err(Error::NoReply(_))));
    // For the finish of the resumed agent.
    gate.open();
    let resumed = harness.resume(handle.id(), common::looping([Step::text("again")])).prompt("go");
    assert_eq!(resumed.execute().await.unwrap().join().await.unwrap().text(), "again");
}

/// The agent it had asked sees that nobody waits any more, and answers what is asked next.
#[tokio::test]
async fn an_interrupt_withdraws_the_request_of_the_tool_it_stops() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let gate = Gate::new();
    let holds = gate.clone();
    let answers = policy(move |session| {
        let gate = holds.clone();
        async move {
            let first = session.recv().await?;
            gate.hold().await;
            assert!(first.is_withdrawn());
            let late = session.cx().reply(&first, text_content("late"));
            assert!(matches!(late, Err(Error::RequestWithdrawn)), "{late:?}");
            let second = session.recv().await?;
            session.cx().reply(&second, text_content("in time"))?;
            Ok(Arc::new(Message::assistant("answered")))
        }
        .boxed()
    });
    let answers = harness.spawn(Agent::new(provider([]), answers)).execute().await.unwrap();
    let to = answers.id();
    let ask = common::tool("ask", move |_, cx| {
        async move {
            let reply = cx.request(to, text_content("q"), Duration::MAX).await?;
            Ok(harness_core::ToolValue::text(reply.text()))
        }
        .boxed()
    });
    let goes_on = policy(|session| {
        async move {
            let request = session.build_request().await?;
            let stopped = session.step(request, common::ONE).await;
            assert!(matches!(stopped, Err(Error::Interrupted)));
            assert!(session.is_interrupted());
            let request = session.build_request().await?;
            session.step(request, common::ONE).await?;
            assert!(!session.is_interrupted());
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let steps = [common::calls("ask", &["a"]), common::calls("ask", &["b"]), Step::text("done")];
    let asks = Agent::new(provider(steps), goes_on).tool(ask);
    let asks = harness.spawn(asks).prompt("go").execute().await.unwrap();
    gate.reached().await;
    asks.interrupt(Some(text_content("try again"))).unwrap();
    while asks.snapshot().history.len() < 4 {
        tokio::task::yield_now().await;
    }
    gate.open();
    assert_eq!(asks.join().await.unwrap().text(), "done");
    assert_eq!(answers.join().await.unwrap().text(), "answered");
    assert_eq!(
        common::brief_history(&asks.snapshot().history),
        [
            r#"user "go""#,
            "assistant calls a",
            r#"tool a="cancelled""#,
            r#"user "try again""#,
            "assistant calls b",
            r#"tool b="in time""#,
            r#"assistant "done""#
        ]
    );
    common::check_settled(&harness, &journal).await;
}
