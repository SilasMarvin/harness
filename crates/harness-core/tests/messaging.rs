//! Agent messaging: identity, routing, sender attribution, request/reply, and inbox waiting.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Events;
use harness_core::Harness;
use harness_core::InboxReservation;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::event::DropReason;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::render_text;
use harness_testing::ScriptedProvider;

fn text(t: &str) -> Content {
    vec![Block::text(t)]
}

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(policy))
}

/// Records the sender of each delivery until its inbox is closed, then returns them
/// comma-separated.
struct Recorder;

#[async_trait]
impl Policy for Recorder {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Recorder".into()
    }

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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Responder".into()
    }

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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Requester".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let reply = session.cx().request(self.to, text("ping"), Duration::MAX).await?;
        if session.try_recv()?.is_some() {
            return Err(harness_core::Error::Failed(
                "the reply must not enter the requester's inbox".into(),
            ));
        }
        let from = reply.from();
        Ok(Arc::new(Message::assistant(format!("{from}|{}", render_text(reply.content())))))
    }
}

#[tokio::test]
async fn deliveries_sent_to_a_reserved_inbox_before_spawn_reach_the_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    main.send(reservation.id(), text("early")).unwrap();
    main.close_inbox(reservation.id()).unwrap();

    let handle =
        harness.spawn(agent(Recorder)).prompt("").inbox(&reservation).execute().await.unwrap();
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
async fn a_spawn_rejected_before_it_takes_the_reservation_can_be_retried() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    main.send(reservation.id(), text("before")).unwrap();

    let rejected = agent(Recorder).layer_spawn(Arc::new(Reject));
    let result = harness.spawn(rejected).inbox(&reservation).execute().await;
    assert!(matches!(result, Err(Error::InvalidSpawn(_))), "got: {:?}", result.err());

    let echo = Arc::new(harness_testing::EchoTool);
    let invalid = agent(Recorder).tool(echo.clone()).tool(echo);
    let result = harness.spawn(invalid).inbox(&reservation).execute().await;
    assert!(matches!(result, Err(Error::InvalidTools(_))), "got: {:?}", result.err());

    main.send(reservation.id(), text("between")).unwrap();
    let handle = harness.spawn(agent(Recorder)).inbox(&reservation).execute().await.unwrap();
    assert_eq!(handle.id(), reservation.id());
    main.close_inbox(handle.id()).unwrap();
    let senders = format!("{0},{0}", main.id());
    assert_eq!(handle.join().await.unwrap().text(), senders, "both queued sends arrive");
    harness.shutdown().await;
}

#[tokio::test]
async fn dropping_a_taken_reservation_leaves_its_agent_reachable() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    let id = reservation.id();
    let handle = harness.spawn(agent(Recorder)).inbox(&reservation).execute().await.unwrap();
    drop(reservation);
    main.send(id, text("after the drop")).unwrap();
    main.close_inbox(id).unwrap();
    assert_eq!(handle.join().await.unwrap().text(), main.id().to_string());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_reservation_takes_one_agent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    let first = harness.spawn(agent(Recorder)).inbox(&reservation).execute().await.unwrap();

    let second = harness.spawn(agent(Recorder)).inbox(&reservation).execute().await;
    assert!(matches!(second, Err(Error::InvalidSpawn(_))), "got: {:?}", second.err());

    main.close_inbox(first.id()).unwrap();
    first.join().await.unwrap();
    let after = harness.spawn(agent(Recorder)).inbox(&reservation).execute().await;
    assert!(matches!(after, Err(Error::InvalidSpawn(_))), "got: {:?}", after.err());
    drop(reservation);
    let err = main.send(first.id(), text("late")).unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn runtime_stamps_the_sender() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let to = handle.id();
    let sender = Cx::for_test(&harness);

    main.send(to, text("from outside")).unwrap();
    sender.send(to, text("from an agent")).unwrap();
    sender.close_inbox(to).unwrap();

    let senders = handle.join().await.unwrap().text();
    assert_eq!(senders, format!("{},{}", main.id(), sender.agent_id()));
    harness.shutdown().await;
}

#[tokio::test]
async fn request_is_answered_by_reply_without_entering_the_inbox() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    let requester =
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SelfRequester".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        cx.request(cx.agent_id(), text("ping"), Duration::MAX).await?;
        Ok(Arc::new(Message::assistant("answered")))
    }
}

#[tokio::test]
async fn an_agent_cannot_request_a_reply_from_itself() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent(SelfRequester)).execute().await.unwrap();
    let out = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("the request fails at once");
    assert!(matches!(out, Err(Error::RequestToSelf)), "got: {out:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_request_an_endpoint_sends_itself_is_not_taken_for_its_reply() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "FinishWhenTold".into()
    }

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
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let main = harness.endpoint();
    let told = Arc::new(tokio::sync::Notify::new());
    let handle = harness.spawn(agent(FinishWhenTold(told.clone()))).execute().await.unwrap();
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
async fn deliveries_left_in_a_dropped_reservation_are_reported() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let reservation = harness.reserve_inbox();
    let id = reservation.id();
    main.send(reservation.id(), text("never read")).unwrap();
    drop(reservation);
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "DiscardAll".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        while let Ok(d) = session.recv().await {
            session.discard(d);
        }
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test]
async fn a_discarded_delivery_is_reported_and_a_waiting_requester_answered() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let main = harness.endpoint();
    let reservation = harness.reserve_inbox();
    let to = reservation.id();
    let gave_up = main.request(to, text("early"), Duration::from_millis(10)).await;
    assert!(matches!(gave_up, Err(Error::TimedOut)), "got: {gave_up:?}");
    main.send(to, text("note")).unwrap();

    let handle = harness.spawn(agent(DiscardAll)).inbox(&reservation).execute().await.unwrap();
    let asked = main.request(to, text("question"), Duration::from_secs(30)).await;
    assert!(
        matches!(&asked, Err(Error::ErrorReply(e)) if matches!(**e, Error::Discarded)),
        "answered at once: {asked:?}"
    );
    main.close_inbox(to).unwrap();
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
async fn deliveries_in_a_reservation_a_failed_spawn_took_are_reported() {
    let journal = Arc::new(harness_testing::MemoryJournal::new());
    journal.fail_after(0);
    let harness = Harness::builder(journal).build();
    let main = harness.endpoint();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let reservation = harness.reserve_inbox();
    main.send(reservation.id(), text("never read")).unwrap();
    let spawn = harness.spawn(agent(Recorder)).inbox(&reservation).execute().await;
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
    assert_eq!(dropped, [(reservation.id(), DropReason::Finished)]);
}

#[tokio::test]
async fn cancelling_the_requester_ends_the_wait() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let silent = harness.reserve_inbox();
    let requester =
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
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    main.send(responder.id(), text("no reply wanted")).unwrap();

    let result = responder.join().await;
    assert!(matches!(result, Err(Error::NotARequest)), "got: {result:?}");
    assert_eq!(result.unwrap_err().to_string(), "delivery is not a request");
    harness.shutdown().await;
}

#[tokio::test]
async fn wait_for_delivery_resolves_on_a_queued_delivery_without_consuming_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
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

    main.close_inbox(cx.agent_id()).unwrap();
    tokio::time::timeout(Duration::from_millis(100), cx.wait_for_delivery())
        .await
        .expect("the delivery is still queued")
        .unwrap();
    harness.shutdown().await;
}

#[tokio::test]
async fn wait_for_delivery_fails_once_the_inbox_is_closed_and_drained() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let cx = Cx::for_test(&harness);
    let waiter = tokio::spawn({
        let cx = cx.clone();
        async move { cx.wait_for_delivery().await }
    });
    tokio::task::yield_now().await;
    harness.endpoint().close_inbox(cx.agent_id()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("closing the inbox must wake the waiter")
        .unwrap();
    assert!(matches!(result, Err(Error::Closed)), "got: {result:?}");
    harness.shutdown().await;
}

/// Reports whether its inbox is closed before the close, with a delivery queued, and drained.
struct Watches;

#[async_trait]
impl Policy for Watches {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Watches".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut seen = vec![session.is_inbox_closed()];
        let cx = session.cx().clone();
        cx.send(cx.agent_id(), text("queued"))?;
        seen.push(session.is_inbox_closed());
        cx.close_inbox(cx.agent_id())?;
        seen.push(session.is_inbox_closed());
        let queued = session.recv().await?;
        assert_eq!(render_text(queued.content()), "queued");
        seen.push(session.is_inbox_closed());
        assert!(matches!(session.recv().await, Err(Error::Closed)));
        Ok(Arc::new(Message::assistant(format!("{seen:?}"))))
    }
}

/// `Session::is_inbox_closed`: "it takes no more deliveries, though those queued before the close
/// are still received".
#[tokio::test]
async fn a_session_says_its_inbox_is_closed_while_deliveries_are_still_queued() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent(Watches)).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "[false, false, true, true]");
}

#[tokio::test]
async fn delivery_to_an_unknown_or_finished_agent_fails() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let stranger = AgentId::new();
    let err = main.close_inbox(stranger).unwrap_err();
    assert!(matches!(err, Error::Unreachable(id) if id == stranger), "got: {err:?}");

    let handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    main.close_inbox(handle.id()).unwrap();
    handle.join().await.unwrap();
    let err = main.send(handle.id(), text("too late")).unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn dropping_the_handle_leaves_the_agent_reachable_and_close_does_not() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();

    let main = harness.endpoint();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let dropped = harness.spawn(agent(Recorder)).execute().await.unwrap();
    let dropped_id = dropped.id();
    drop(dropped);
    main.send(dropped_id, text("hi")).unwrap();
    main.close_inbox(dropped_id).unwrap();
    harness_testing::drain_events(rx, 1, Duration::from_secs(3)).await;

    let closed = harness.spawn(agent(Recorder)).execute().await.unwrap();
    closed.close_inbox();
    let err = main.send(closed.id(), text("hi")).unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_handle_does_not_fail_an_in_flight_request() {
    /// Replies after a delay.
    struct SlowResponder;
    #[async_trait]
    impl Policy for SlowResponder {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "SlowResponder".into()
        }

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
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "ReportingRequester".into()
        }

        async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
            let reply = session.cx().request(self.to, text("ping"), Duration::MAX).await;
            let reply = reply.map(|d| render_text(d.content()));
            let _ = self.done.lock().unwrap().take().unwrap().send(reply);
            Ok(Arc::new(Message::assistant("")))
        }
    }

    let harness = Harness::builder(Arc::new(NoopJournal)).build();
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
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "TakeOneAndQuit".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.recv().await?;
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_to_an_agent_that_finishes_without_replying_fails_with_no_reply() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let me = harness.endpoint();
    let recipient = harness.spawn(agent(TakeOneAndQuit)).execute().await.unwrap();
    let to = recipient.id();
    let result = me.request(to, text("hello?"), Duration::MAX).await;
    assert!(matches!(result, Err(Error::NoReply(id)) if id == to), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_request_times_out_and_the_late_reply_is_refused() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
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
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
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
async fn an_error_reply_fails_the_request_with_its_error() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let ask = asker.request(answerer.id(), text("q"), Duration::from_secs(3));
    let answer = async {
        let request = answerer.recv().await.unwrap();
        answerer.reply_error(&request, Error::Failed("cannot answer".into())).unwrap();
    };
    let (result, ()) = tokio::join!(ask, answer);
    assert!(
        matches!(&result, Err(Error::ErrorReply(e)) if matches!(&**e, Error::Failed(m) if m == "cannot answer")),
        "got: {result:?}"
    );
    harness.shutdown().await;
}

/// Answers every delivery with an error, and returns what came of each.
struct Refuses;

#[async_trait]
impl Policy for Refuses {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Refuses".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let mut replied = Vec::new();
        while let Ok(delivery) = session.recv().await {
            let reply = session.cx().reply_error(&delivery, Error::Failed("not mine".into()));
            replied.push(match reply {
                Ok(()) => "replied",
                Err(Error::NotARequest) => "no request",
                Err(_) => "failed",
            });
        }
        Ok(Arc::new(Message::assistant(replied.join(", "))))
    }
}

#[tokio::test]
async fn an_agent_answers_a_request_with_an_error() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let refuses = harness.spawn(agent(Refuses)).execute().await.unwrap();
    let asked = main.request(refuses.id(), text("q"), Duration::MAX).await;
    assert!(
        matches!(&asked, Err(Error::ErrorReply(e)) if matches!(&**e, Error::Failed(m) if m == "not mine")),
        "got: {asked:?}"
    );
    main.send(refuses.id(), text("note")).unwrap();
    refuses.close_inbox();
    assert_eq!(refuses.join().await.unwrap().text(), "replied, no request");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_shows_its_recipient_when_the_requester_stops_waiting() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let result = asker.request(answerer.id(), text("q"), Duration::from_millis(10)).await;
    assert!(matches!(result, Err(Error::TimedOut)));
    let request = answerer.recv().await.unwrap();
    assert!(request.is_withdrawn());

    asker.send(answerer.id(), text("note")).unwrap();
    let note = answerer.recv().await.unwrap();
    assert!(!note.is_withdrawn(), "only requests can be withdrawn");
    harness.shutdown().await;
}

/// `Endpoint`: "Dropping it unregisters its id. Requests agents made to it then fail with
/// `Error::NoReply`, and replies to its own requests are refused."
#[tokio::test]
async fn dropping_an_endpoint_unregisters_it_and_ends_the_requests_made_to_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let (endpoint, other) = (harness.endpoint(), harness.endpoint());
    let (id, cx) = (endpoint.id(), Cx::for_test(&harness));
    let mut taken = cx.request(id, text("taken"), Duration::MAX).boxed();
    assert!(futures::poll!(&mut taken).is_pending());
    let holds = endpoint.recv().await.unwrap();
    let mut queued = cx.request(id, text("queued"), Duration::MAX).boxed();
    assert!(futures::poll!(&mut queued).is_pending());
    let mut own = endpoint.request(other.id(), text("own"), Duration::MAX).boxed();
    assert!(futures::poll!(&mut own).is_pending());
    drop(own);
    let taken_id = harness.reserve_inbox_at(id).err();
    assert!(matches!(taken_id, Some(Error::DuplicateAgent(at)) if at == id), "{taken_id:?}");

    drop(endpoint);
    for asked in [taken, queued] {
        let answer = asked.now_or_never().expect("nobody is left to answer");
        assert!(matches!(answer, Err(Error::NoReply(at)) if at == id), "{answer:?}");
    }
    assert!(holds.is_withdrawn());
    let sent = cx.send(id, text("late"));
    assert!(matches!(sent, Err(Error::Unreachable(at)) if at == id), "{sent:?}");
    harness.reserve_inbox_at(id).expect("the id is free");
    let asked = other.recv().await.unwrap();
    let replied = other.reply(&asked, text("late"));
    assert!(matches!(replied, Err(Error::RequestWithdrawn)), "{replied:?}");
    harness.shutdown().await;
}

/// Asks `to`, and discards the reply.
struct DiscardsReply(AgentId);

#[async_trait]
impl Policy for DiscardsReply {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "DiscardsReply".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let reply = session.cx().request(self.0, text("q"), Duration::MAX).await?;
        session.discard(reply);
        Ok(Arc::new(Message::assistant("done")))
    }
}

/// `DeliveryDropped::correlation`: "The id pairing the request with its reply".
#[tokio::test]
async fn a_discarded_reply_is_reported_as_one() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(64).unwrap());
    let responder = harness.spawn(agent(Responder)).execute().await.unwrap();
    let asks = harness.spawn(agent(DiscardsReply(responder.id()))).execute().await.unwrap();
    asks.join().await.unwrap();
    harness.shutdown().await;
    let mut dropped = Vec::new();
    while let Ok(event) = events.recv().await {
        if let Event::DeliveryDropped(event) = &*event {
            dropped.push((event.from, event.correlation.is_some(), event.reason));
        }
    }
    assert_eq!(dropped, [(responder.id(), true, DropReason::Discarded)]);
}

/// Sends `done` to `to`, then waits until cancelled.
struct SendThenWait {
    to: AgentId,
}

#[async_trait]
impl Policy for SendThenWait {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "SendThenWait".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().send(self.to, text("done"))?;
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_closes_every_endpoint_after_the_agents_stop() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let idle = harness.endpoint();
    let handle =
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
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    drop(harness);
    let received = tokio::time::timeout(Duration::from_secs(5), main.recv()).await;
    assert!(matches!(received, Ok(Err(Error::Closed))), "got: {received:?}");
}

/// A tool named `ask` that requests a reply from the agent `to` names and returns its text,
/// keeping every error a request fails with. With `own_task`, it awaits the request on a task
/// of its own, with a short timeout.
#[derive(Default)]
struct Ask {
    errors: Mutex<Vec<Error>>,
}

#[async_trait]
impl harness_core::DynTool for Ask {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "ask".into(),
            description: "Ask another agent.".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn invoke(
        &self,
        input: serde_json::Value,
        cx: Cx,
    ) -> Result<harness_core::ToolValue, harness_core::ToolError> {
        let to = serde_json::from_value(input["to"].clone()).expect("an agent id");
        let reply = if input["own_task"] == true {
            let request =
                async move { cx.request(to, text("question"), Duration::from_millis(200)).await };
            tokio::spawn(request).await.expect("the request's task")
        } else {
            cx.request(to, text("question"), Duration::from_secs(10)).await
        };
        match reply {
            Ok(reply) => Ok(harness_core::ToolValue::text(reply.text())),
            Err(e) => {
                self.errors.lock().unwrap().push(e.clone());
                Err(harness_core::ToolError::message(e))
            }
        }
    }
}

/// Runs model turns, with their tool calls, until a reply has no tool use.
async fn run_turn(session: &mut Session) -> Result<Arc<Message>> {
    loop {
        let request = session.build_request().await?;
        let outcome = session.step(request, NonZeroUsize::new(16).unwrap()).await?;
        if outcome.tool_uses().is_empty() {
            return Ok(outcome.message);
        }
    }
}

/// Answers each request with a turn on it.
struct Serve;

#[async_trait]
impl Policy for Serve {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Serve".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        while let Ok(delivery) = session.recv().await {
            let content = delivery.content().clone();
            session.push(Message::new(harness_core::Role::User, content)).await?;
            let answer = run_turn(session).await?;
            session.cx().reply(&delivery, answer.content.clone())?;
        }
        Ok(Arc::new(Message::assistant("")))
    }
}

/// Runs a turn on its prompt.
struct Turn;

#[async_trait]
impl Policy for Turn {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Turn".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        run_turn(session).await
    }
}

/// A scripted turn that asks `to`, on a task of its own if `own_task`, then answers `answer`.
fn asking(to: AgentId, answer: &str, own_task: bool) -> Arc<ScriptedProvider> {
    let input = serde_json::json!({"to": to, "own_task": own_task});
    let ask = harness_testing::Step::tool_use("ask-1", "ask", input);
    Arc::new(ScriptedProvider::new([ask, harness_testing::Step::text(answer)]))
}

/// How the last agent of [`ask_along`]'s chain asks the first.
#[derive(Clone, Copy, PartialEq)]
enum Closing {
    No,
    OnToolTask,
    OnOwnTask,
}

/// Starts a chain of agents in which each asks the next from a tool call, and the last asks the
/// first as `closing` says. Returns the agents' ids, the first one's answer, and the errors their
/// requests failed with.
async fn ask_along(agents: usize, closing: Closing) -> (Vec<AgentId>, String, Vec<Error>) {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let ask = Arc::new(Ask::default());
    let reservations: Vec<_> = (0..agents).map(|_| harness.reserve_inbox()).collect();
    let mut handles = Vec::new();
    for (i, reservation) in reservations.iter().enumerate() {
        let answer = format!("answer {i}");
        let provider = match reservations.get(i + 1) {
            Some(next) => asking(next.id(), &answer, false),
            None if closing != Closing::No => {
                asking(reservations[0].id(), &answer, closing == Closing::OnOwnTask)
            }
            None => Arc::new(ScriptedProvider::new([harness_testing::Step::text(answer)])),
        };
        let policy: Arc<dyn Policy> = if i == 0 { Arc::new(Turn) } else { Arc::new(Serve) };
        let agent = Agent::new(provider, policy).tool(ask.clone());
        let spawn = harness.spawn(agent).inbox(reservation);
        let spawn = if i == 0 { spawn.prompt("go") } else { spawn };
        handles.push(spawn.execute().await.unwrap());
    }
    let answer = handles[0].join().await.unwrap().text();
    for handle in &handles[1..] {
        handle.close_inbox();
        handle.join().await.unwrap();
    }
    harness.shutdown().await;
    let errors = std::mem::take(&mut *ask.errors.lock().unwrap());
    (reservations.iter().map(InboxReservation::id).collect(), answer, errors)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_closes_a_cycle_of_two_or_three_agents_fails_at_once() {
    for agents in [2, 3] {
        let (ids, answer, errors) = ask_along(agents, Closing::OnToolTask).await;
        assert_eq!(answer, "answer 0", "the cycle's first request is still answered");
        let [Error::RequestCycle(cycle)] = &errors[..] else { panic!("got: {errors:?}") };
        let last = ids.len() - 1;
        let expected: Vec<AgentId> =
            std::iter::once(ids[last]).chain(ids[..last].iter().copied()).collect();
        assert_eq!(*cycle, expected, "the requester first, then the agents it would wait on");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chain_of_requests_that_closes_no_cycle_succeeds() {
    let (_, answer, errors) = ask_along(3, Closing::No).await;
    assert_eq!(answer, "answer 0");
    assert!(errors.is_empty(), "got: {errors:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_awaited_on_a_task_of_its_own_falls_back_to_its_timeout() {
    let (_, answer, errors) = ask_along(2, Closing::OnOwnTask).await;
    assert_eq!(answer, "answer 0");
    assert!(matches!(&errors[..], [Error::TimedOut]), "got: {errors:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_from_a_policy_counts_toward_a_cycle() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let ask = Arc::new(Ask::default());
    let (requester, server) = (harness.reserve_inbox(), harness.reserve_inbox());
    let serve = Agent::new(asking(requester.id(), "served", false), Arc::new(Serve));
    let serve = harness.spawn(serve.tool(ask.clone())).inbox(&server).execute().await.unwrap();
    let policy = Requester { to: server.id() };
    let requesting = harness.spawn(agent(policy)).inbox(&requester).execute().await.unwrap();

    let answer = requesting.join().await.unwrap().text();
    assert_eq!(answer, format!("{}|served", server.id()));
    let errors = std::mem::take(&mut *ask.errors.lock().unwrap());
    let [Error::RequestCycle(cycle)] = &errors[..] else { panic!("got: {errors:?}") };
    assert_eq!(*cycle, [server.id(), requester.id()]);
    serve.close_inbox();
    serve.join().await.unwrap();
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_endpoints_request_never_counts_toward_a_cycle() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let main = harness.endpoint();
    let ask = Arc::new(Ask::default());
    let serve = Agent::new(asking(main.id(), "served", false), Arc::new(Serve)).tool(ask.clone());
    let serve = harness.spawn(serve).execute().await.unwrap();
    let answer_back = async {
        let question = main.recv().await.unwrap();
        main.reply(&question, text("from main")).unwrap();
    };
    let request = main.request(serve.id(), text("go"), Duration::from_secs(10));
    let both = async { tokio::join!(request, answer_back) };
    let (reply, ()) =
        tokio::time::timeout(Duration::from_secs(5), both).await.unwrap_or_else(|_| {
            panic!("the agent did not ask: {:?}", ask.errors.lock().unwrap());
        });
    assert_eq!(reply.unwrap().text(), "served");
    assert!(ask.errors.lock().unwrap().is_empty());
    serve.close_inbox();
    serve.join().await.unwrap();
    harness.shutdown().await;
}
