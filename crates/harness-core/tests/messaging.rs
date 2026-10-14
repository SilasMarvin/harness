//! Agent messaging: identity, routing, sender attribution, request/reply, and inbox waiting.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Cx;
use harness_core::DropReason;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::Spawn;
use harness_core::SpawnReq;
use harness_core::Text;
use harness_core::render_text;
use harness_testing::ScriptedProvider;

fn text(t: &str) -> Content {
    vec![Box::new(Text { text: t.into() })]
}

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(policy))
}

/// Records the sender of each delivery until its inbox is closed, then returns them
/// comma-separated.
struct Recorder;

#[async_trait]
impl Policy for Recorder {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut senders = Vec::new();
        while let Ok(d) = session.recv().await {
            senders.push(d.from().to_string());
        }
        Ok(Arc::new(Message::assistant(senders.join(","))))
    }
}

/// Replies `re: <text>` to every delivery.
struct Responder;

#[async_trait]
impl Policy for Responder {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        while let Ok(d) = session.recv().await {
            let reply = format!("re: {}", render_text(d.content()));
            session.cx().reply(&d, text(&reply))?;
        }
        Ok(Arc::new(Message::assistant("")))
    }
}

/// Requests `ping` from `to` and returns `<replier id>|<reply text>`.
struct Requester {
    to: AgentId,
}

#[async_trait]
impl Policy for Requester {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let reply = session.cx().request(self.to, text("ping"), Duration::MAX).await?;
        if session.try_recv()?.is_some() {
            return Err(harness_core::Error::Policy(
                "the reply must not enter the requester's inbox".into(),
            ));
        }
        let from = reply.from();
        Ok(Arc::new(Message::assistant(format!("{from}|{}", render_text(reply.content())))))
    }
}

#[tokio::test]
async fn deliveries_sent_to_a_reserved_mailbox_before_spawn_reach_the_agent() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    main.send(mailbox.id(), text("early")).unwrap();
    main.close(mailbox.id()).unwrap();

    let mut handle =
        harness.spawn(agent(Recorder)).prompt("").inbox(&mailbox).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), main.id().to_string());
    harness.shutdown().await;
}

/// Rejects every spawn.
struct Reject;

#[async_trait]
impl Middleware<Spawn> for Reject {
    async fn handle(&self, _req: SpawnReq, _next: Next<Spawn>) -> Result<AgentHandle> {
        Err(Error::InvalidSpawn("rejected".into()))
    }
}

#[tokio::test]
async fn a_spawn_rejected_before_it_takes_the_mailbox_can_be_retried() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    main.send(mailbox.id(), text("before")).unwrap();

    let rejected = agent(Recorder).layer_spawn(Arc::new(Reject));
    let result = harness.spawn(rejected).inbox(&mailbox).execute().await;
    assert!(matches!(result, Err(Error::InvalidSpawn(_))), "got: {:?}", result.err());

    let echo = Arc::new(harness_testing::EchoTool);
    let invalid = agent(Recorder).tool(echo.clone()).tool(echo);
    let result = harness.spawn(invalid).inbox(&mailbox).execute().await;
    assert!(matches!(result, Err(Error::InvalidTools(_))), "got: {:?}", result.err());

    main.send(mailbox.id(), text("between")).unwrap();
    let mut handle = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await.unwrap();
    assert_eq!(handle.id(), mailbox.id());
    main.close(handle.id()).unwrap();
    let senders = format!("{0},{0}", main.id());
    assert_eq!(handle.join().await.unwrap().text(), senders, "both queued sends arrive");
    harness.shutdown().await;
}

#[tokio::test]
async fn dropping_a_taken_mailbox_leaves_its_agent_reachable() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    let id = mailbox.id();
    let mut handle = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await.unwrap();
    drop(mailbox);
    main.send(id, text("after the drop")).unwrap();
    main.close(id).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), main.id().to_string());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_mailbox_takes_one_agent() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    let mut first = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await.unwrap();

    let second = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await;
    assert!(matches!(second, Err(Error::InvalidSpawn(_))), "got: {:?}", second.err());

    main.close(first.id()).unwrap();
    first.join().await.unwrap();
    let after = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await;
    assert!(matches!(after, Err(Error::InvalidSpawn(_))), "got: {:?}", after.err());
    drop(mailbox);
    let err = main.send(first.id(), text("late")).unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn runtime_stamps_the_sender() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let mut handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let to = handle.id();
    let sender = Cx::for_test(&harness);

    main.send(to, text("from outside")).unwrap();
    sender.send(to, text("from an agent")).unwrap();
    sender.close(to).unwrap();

    let senders = handle.join().await.unwrap().text();
    assert_eq!(senders, format!("{},{}", main.id(), sender.agent_id()));
    harness.shutdown().await;
}

#[tokio::test]
async fn request_is_answered_by_reply_without_entering_the_inbox() {
    let harness = Harness::builder().build();
    let responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    let mut requester =
        harness.spawn(agent(Requester { to: responder.id() })).prompt("").execute().await.unwrap();

    let out = tokio::time::timeout(Duration::from_secs(3), requester.join())
        .await
        .expect("request must complete")
        .unwrap();
    assert_eq!(out.text(), format!("{}|re: ping", responder.id()));
    harness.shutdown().await;
}

/// Requests `ping` from itself, waiting as long as it takes.
struct SelfRequester;

#[async_trait]
impl Policy for SelfRequester {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        cx.request(cx.agent_id(), text("ping"), Duration::MAX).await?;
        Ok(Arc::new(Message::assistant("answered")))
    }
}

#[tokio::test]
async fn an_agent_cannot_request_a_reply_from_itself() {
    let harness = Harness::builder().build();
    let mut handle = harness.spawn(agent(SelfRequester)).execute().await.unwrap();
    let out = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("the request fails at once");
    assert!(matches!(out, Err(Error::RequestToSelf)), "got: {out:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_request_an_endpoint_sends_itself_is_not_taken_for_its_reply() {
    let harness = Harness::builder().build();
    let endpoint = Arc::new(harness.endpoint());
    let request = tokio::spawn({
        let endpoint = endpoint.clone();
        async move { endpoint.request(endpoint.id(), text("ping"), Duration::MAX).await }
    });
    let d = endpoint.recv().await.unwrap();
    endpoint.reply(&d, text(&format!("re: {}", d.text()))).unwrap();
    assert_eq!(request.await.unwrap().unwrap().text(), "re: ping");
    harness.shutdown().await;
}

/// Finishes once told to, leaving its inbox unread.
struct FinishWhenTold(Arc<tokio::sync::Notify>);

#[async_trait]
impl Policy for FinishWhenTold {
    async fn run(&self, _session: &mut Session) -> Result<Arc<Message>> {
        self.0.notified().await;
        Ok(Arc::new(Message::assistant("")))
    }
}

/// Every event the subscription yields until it ends.
async fn received(events: Events) -> Vec<Arc<Event>> {
    events.collect().await
}

#[tokio::test]
async fn deliveries_left_unread_are_reported_before_the_agent_finishes() {
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let main = harness.endpoint();
    let told = Arc::new(tokio::sync::Notify::new());
    let mut handle = harness.spawn(agent(FinishWhenTold(told.clone()))).execute().await.unwrap();
    let to = handle.id();
    main.send(to, text("unread")).unwrap();
    // The request is queued when first polled, before the agent is told to finish.
    let request = main.request(to, text("unanswered"), Duration::MAX);
    let (asked, joined) = tokio::join!(request, async {
        told.notify_one();
        handle.join().await
    });
    joined.unwrap();
    assert!(matches!(asked, Err(Error::NoReply(_))), "got: {asked:?}");
    harness.shutdown().await;

    let mine: Vec<_> =
        received(rx).await.into_iter().filter(|e| e.agent() == Some(handle.id())).collect();
    let dropped: Vec<_> = mine
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::DeliveryDropped(e) => Some(e),
            _ => None,
        })
        .map(|d| (d.from, d.correlation.is_some(), d.reason))
        .collect();
    let main_id = main.id();
    assert_eq!(
        dropped,
        [(main_id, false, DropReason::Finished), (main_id, true, DropReason::Finished)]
    );
    assert!(
        matches!(mine.last().unwrap().as_ref(), Event::AgentFinished(_)),
        "AgentFinished comes last"
    );
}

#[tokio::test]
async fn deliveries_left_in_a_dropped_mailbox_are_reported() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let rx = harness.subscribe();
    let mailbox = harness.mailbox();
    let id = mailbox.id();
    main.send(mailbox.id(), text("never read")).unwrap();
    drop(mailbox);
    harness.shutdown().await;

    let dropped: Vec<_> = received(rx)
        .await
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::DeliveryDropped(e) => Some(e),
            _ => None,
        })
        .map(|d| (d.agent, d.from, d.reason))
        .collect();
    assert_eq!(dropped, [(id, main.id(), DropReason::Finished)]);
}

/// Discards every delivery until its inbox is closed.
struct DiscardAll;

#[async_trait]
impl Policy for DiscardAll {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        while let Ok(d) = session.recv().await {
            session.discard(d);
        }
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test]
async fn a_discarded_delivery_is_reported_and_a_waiting_requester_answered() {
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let main = harness.endpoint();
    let mailbox = harness.mailbox();
    let to = mailbox.id();
    let gave_up = main.request(to, text("early"), Duration::from_millis(10)).await;
    assert!(matches!(gave_up, Err(Error::TimedOut)), "got: {gave_up:?}");
    main.send(to, text("note")).unwrap();

    let mut handle = harness.spawn(agent(DiscardAll)).inbox(&mailbox).execute().await.unwrap();
    let asked = main.request(to, text("question"), Duration::from_secs(30)).await;
    assert!(matches!(asked, Err(Error::ErrorReply(_))), "answered at once: {asked:?}");
    main.close(to).unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let dropped: Vec<_> = received(rx)
        .await
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::DeliveryDropped(e) => Some(e),
            _ => None,
        })
        .map(|d| (d.correlation.is_some(), d.reason))
        .collect();
    assert_eq!(
        dropped,
        [
            (true, DropReason::Withdrawn),
            (false, DropReason::Discarded),
            (true, DropReason::Discarded)
        ]
    );
}

#[tokio::test]
async fn deliveries_in_a_mailbox_a_failed_spawn_took_are_reported() {
    let journal = Arc::new(harness_testing::MemoryJournal::new());
    journal.fail_after(0);
    let harness = Harness::builder().journal(journal).build();
    let main = harness.endpoint();
    let rx = harness.subscribe();
    let mailbox = harness.mailbox();
    main.send(mailbox.id(), text("never read")).unwrap();
    let spawn = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await;
    assert!(matches!(spawn, Err(Error::Journal(_))), "got: {:?}", spawn.err());
    harness.shutdown().await;

    let dropped: Vec<_> = received(rx)
        .await
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::DeliveryDropped(e) => Some(e),
            _ => None,
        })
        .map(|d| (d.agent, d.reason))
        .collect();
    assert_eq!(dropped, [(mailbox.id(), DropReason::Finished)]);
}

#[tokio::test]
async fn cancelling_the_requester_ends_the_wait() {
    let harness = Harness::builder().build();
    let silent = harness.mailbox();
    let mut requester =
        harness.spawn(agent(Requester { to: silent.id() })).prompt("").execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    requester.cancel();

    let result = tokio::time::timeout(Duration::from_secs(3), requester.join())
        .await
        .expect("cancel must end the wait");
    assert!(matches!(result, Err(Error::Cancelled)), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn replying_to_an_unrequested_delivery_fails() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let mut responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    main.send(responder.id(), text("no reply wanted")).unwrap();

    let result = responder.join().await;
    assert!(matches!(result, Err(Error::NoReplyTo)), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn wait_for_delivery_resolves_on_a_queued_delivery_without_consuming_it() {
    let harness = Harness::builder().build();
    let cx = Cx::for_test(&harness);
    let main = harness.endpoint();

    let idle = tokio::time::timeout(Duration::from_millis(20), cx.wait_for_delivery()).await;
    assert!(idle.is_err(), "an empty inbox has no delivery");

    let waiter = tokio::spawn({
        let cx = cx.clone();
        async move { cx.wait_for_delivery().await }
    });
    tokio::task::yield_now().await;
    main.send(cx.agent_id(), text("hi")).unwrap();
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("a queued delivery must wake the waiter")
        .unwrap()
        .unwrap();

    main.close(cx.agent_id()).unwrap();
    tokio::time::timeout(Duration::from_millis(100), cx.wait_for_delivery())
        .await
        .expect("the delivery is still queued")
        .unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn wait_for_delivery_fails_once_the_inbox_is_closed_and_drained() {
    let harness = Harness::builder().build();
    let cx = Cx::for_test(&harness);
    let waiter = tokio::spawn({
        let cx = cx.clone();
        async move { cx.wait_for_delivery().await }
    });
    tokio::task::yield_now().await;
    harness.endpoint().close(cx.agent_id()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("closing the inbox must wake the waiter")
        .unwrap();
    assert!(matches!(result, Err(Error::Closed)), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn delivery_to_an_unknown_or_finished_agent_fails() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let stranger = AgentId::new();
    let err = main.close(stranger).unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(id) if id == stranger), "got: {err:?}");

    let mut handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    main.close(handle.id()).unwrap();
    handle.join().await.unwrap();
    let err = main.send(handle.id(), text("too late")).unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn dropping_the_handle_leaves_the_agent_reachable_and_close_does_not() {
    let harness = Harness::builder().build();

    let main = harness.endpoint();
    let rx = harness.subscribe();
    let dropped = harness.spawn(agent(Recorder)).execute().await.unwrap();
    let dropped_id = dropped.id();
    drop(dropped);
    main.send(dropped_id, text("hi")).unwrap();
    main.close(dropped_id).unwrap();
    harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;

    let closed = harness.spawn(agent(Recorder)).execute().await.unwrap();
    closed.close();
    let err = main.send(closed.id(), text("hi")).unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_handle_does_not_fail_an_in_flight_request() {
    /// Replies after a delay.
    struct SlowResponder;
    #[async_trait]
    impl Policy for SlowResponder {
        async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
            while let Ok(d) = session.recv().await {
                tokio::time::sleep(Duration::from_millis(100)).await;
                session.cx().reply(&d, text("late"))?;
            }
            Ok(Arc::new(Message::assistant("")))
        }
    }

    /// Requests from `to` and sends the outcome to `done`.
    struct ReportingRequester {
        to: AgentId,
        done: Mutex<Option<tokio::sync::oneshot::Sender<Result<String>>>>,
    }
    #[async_trait]
    impl Policy for ReportingRequester {
        async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
            let reply = session.cx().request(self.to, text("ping"), Duration::MAX).await;
            let reply = reply.map(|d| render_text(d.content()));
            let _ = self.done.lock().unwrap().take().unwrap().send(reply);
            Ok(Arc::new(Message::assistant("")))
        }
    }

    let harness = Harness::builder().build();
    let responder = harness.spawn(agent(SlowResponder)).prompt("").execute().await.unwrap();
    let (done, outcome) = tokio::sync::oneshot::channel();
    let requester = ReportingRequester { to: responder.id(), done: Mutex::new(Some(done)) };
    let requester = harness.spawn(agent(requester)).prompt("").execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(requester);

    let reply = tokio::time::timeout(Duration::from_secs(3), outcome).await.unwrap().unwrap();
    assert_eq!(reply.unwrap(), "late");
    drop(responder);
    harness.shutdown().await;
}

/// Takes one delivery and finishes without replying.
struct TakeOneAndQuit;

#[async_trait]
impl Policy for TakeOneAndQuit {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.recv().await?;
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_to_an_agent_that_finishes_without_replying_fails_with_no_reply() {
    let harness = Harness::builder().build();
    let me = harness.endpoint();
    let recipient = harness.spawn(agent(TakeOneAndQuit)).execute().await.unwrap();
    let to = recipient.id();
    let result = me.request(to, text("hello?"), Duration::MAX).await;
    assert!(matches!(result, Err(Error::NoReply(id)) if id == to), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_request_times_out_and_the_late_reply_is_refused() {
    let harness = Harness::builder().build();
    let silent = harness.endpoint();
    let cx = Cx::for_test(&harness);
    let result = cx.request(silent.id(), text("hello?"), Duration::from_millis(20)).await;
    assert!(matches!(result, Err(Error::TimedOut)), "got: {result:?}");
    let request = silent.recv().await.unwrap();
    let late = silent.reply(&request, text("sorry"));
    assert!(matches!(late, Err(Error::RequestWithdrawn)), "got: {late:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_endpoint_requests_from_agents_and_receives_their_sends() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let responder = harness.spawn(agent(Responder)).execute().await.unwrap();
    let reply = main.request(responder.id(), text("ping"), Duration::MAX).await.unwrap();
    assert_eq!((reply.text(), reply.from()), ("re: ping".to_string(), responder.id()));

    let cx = Cx::for_test(&harness);
    cx.send(main.id(), text("note")).unwrap();
    let note = main.recv().await.unwrap();
    assert_eq!((note.text(), note.from()), ("note".to_string(), cx.agent_id()));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_reply_fails_the_request_with_its_message() {
    let harness = Harness::builder().build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let ask = asker.request(answerer.id(), text("q"), Duration::from_secs(3));
    let answer = async {
        let request = answerer.recv().await.unwrap();
        answerer.reply_error(&request, "cannot answer").unwrap();
    };
    let (result, ()) = tokio::join!(ask, answer);
    assert!(matches!(result, Err(Error::ErrorReply(m)) if m == "cannot answer"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_shows_its_recipient_when_the_requester_stops_waiting() {
    let harness = Harness::builder().build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let result = asker.request(answerer.id(), text("q"), Duration::from_millis(10)).await;
    assert!(matches!(result, Err(Error::TimedOut)));
    let request = answerer.recv().await.unwrap();
    assert!(request.is_withdrawn());
    request.withdrawn().await;

    asker.send(answerer.id(), text("note")).unwrap();
    let note = answerer.recv().await.unwrap();
    assert!(!note.is_withdrawn(), "only requests can be withdrawn");
    harness.shutdown().await;
}

/// Sends `done` to `to`, then waits until cancelled.
struct SendThenWait {
    to: AgentId,
}

#[async_trait]
impl Policy for SendThenWait {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().send(self.to, text("done"))?;
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_closes_every_endpoint_after_the_agents_stop() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let idle = harness.endpoint();
    let mut handle =
        harness.spawn(agent(SendThenWait { to: main.id() })).prompt("").execute().await.unwrap();
    let waiting = tokio::spawn(async move { idle.recv().await });
    tokio::task::yield_now().await;

    harness.shutdown().await;
    assert!(matches!(handle.join().await, Err(Error::ShutDown)));
    assert_eq!(main.recv().await.unwrap().text(), "done", "what was queued is still received");
    assert!(matches!(main.recv().await, Err(Error::Closed)));
    let waited = tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
    assert!(matches!(waited, Err(Error::Closed)), "a waiting recv ends");
    assert!(matches!(harness.endpoint().recv().await, Err(Error::Closed)));
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_harness_closes_every_endpoint_once_the_agents_stop() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    drop(harness);
    let received = tokio::time::timeout(Duration::from_secs(5), main.recv()).await;
    assert!(matches!(received, Ok(Err(Error::Closed))), "got: {received:?}");
}
