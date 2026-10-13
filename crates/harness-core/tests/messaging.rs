//! Agent messaging: identity, routing, sender attribution, request/reply, and inbox waiting.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use harness_core::Address;
use harness_core::Agent;
use harness_core::AgentFinished;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Cx;
use harness_core::DeliveryDropped;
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
use harness_core::Signal;
use harness_core::Spawn;
use harness_core::SpawnReq;
use harness_core::Text;
use harness_core::render_text;
use harness_testing::ScriptedProvider;

fn text(t: &str) -> Content {
    vec![Box::new(Text { text: t.into() })]
}

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(policy))
}

/// Records the sender of each delivery until interrupted or closed, then returns them
/// comma-separated (`none` for an unattributed delivery).
struct Recorder;

#[async_trait]
impl Policy for Recorder {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let mut senders = Vec::new();
        while let Ok(Signal::Deliver(d)) = session.next_signal().await {
            senders.push(d.from().map_or_else(|| "none".to_string(), |id| id.to_string()));
        }
        Ok(Arc::new(Message::assistant(senders.join(","))))
    }
}

/// Replies `re: <text>` to every delivery.
struct Responder;

#[async_trait]
impl Policy for Responder {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        while let Ok(Signal::Deliver(d)) = session.next_signal().await {
            let reply = format!("re: {}", render_text(d.content()));
            session.cx().reply(&d, text(&reply)).await?;
        }
        Ok(Arc::new(Message::assistant("")))
    }
}

/// Requests `ping` from `to` and returns `<replier id>|<reply text>`.
struct Requester {
    to: Address,
}

#[async_trait]
impl Policy for Requester {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let reply = session.cx().request(&self.to, text("ping"), Duration::MAX).await?;
        if session.try_signal().is_some() {
            return Err(harness_core::Error::Policy(
                "the reply must not enter the requester's inbox".into(),
            ));
        }
        let from = reply.from().expect("replies are attributed");
        Ok(Arc::new(Message::assistant(format!("{from}|{}", render_text(reply.content())))))
    }
}

#[tokio::test]
async fn handle_id_matches_address_id() {
    let harness = Harness::builder().build();

    let fresh = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    assert_eq!(fresh.id(), fresh.address().id());

    let mailbox = harness.mailbox();
    let reserved = mailbox.id();
    let adopted =
        harness.spawn(agent(Recorder)).prompt("").inbox(&mailbox).execute().await.unwrap();
    assert_eq!(adopted.id(), reserved);
    assert_eq!(adopted.id(), adopted.address().id());
    harness.shutdown().await;
}

#[tokio::test]
async fn signals_sent_to_a_reserved_mailbox_before_spawn_reach_the_agent() {
    let harness = Harness::builder().build();
    let mailbox = harness.mailbox();
    let address = mailbox.address();
    harness.send(&address, text("early")).await.unwrap();
    address.send(Signal::Interrupt).await.unwrap();

    let mut handle =
        harness.spawn(agent(Recorder)).prompt("").inbox(&mailbox).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "none");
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
    let mailbox = harness.mailbox();
    let address = mailbox.address();
    harness.send(&address, text("before")).await.unwrap();

    let rejected = agent(Recorder).layer_spawn(Arc::new(Reject));
    let result = harness.spawn(rejected).inbox(&mailbox).execute().await;
    assert!(matches!(result, Err(Error::InvalidSpawn(_))), "got: {:?}", result.err());

    let echo = Arc::new(harness_testing::EchoTool);
    let invalid = agent(Recorder).tool(echo.clone()).tool(echo);
    let result = harness.spawn(invalid).inbox(&mailbox).execute().await;
    assert!(matches!(result, Err(Error::InvalidTools(_))), "got: {:?}", result.err());

    harness.send(&address, text("between")).await.unwrap();
    let mut handle = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await.unwrap();
    assert_eq!(handle.id(), mailbox.id());
    address.send(Signal::Interrupt).await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "none,none", "both queued sends arrive");
    harness.shutdown().await;
}

#[tokio::test]
async fn dropping_a_taken_mailbox_leaves_its_agent_reachable() {
    let harness = Harness::builder().build();
    let mailbox = harness.mailbox();
    let address = mailbox.address();
    let mut handle = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await.unwrap();
    drop(mailbox);
    harness.send(&address, text("after the drop")).await.unwrap();
    address.send(Signal::Interrupt).await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "none");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_mailbox_takes_one_agent() {
    let harness = Harness::builder().build();
    let mailbox = harness.mailbox();
    let mut first = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await.unwrap();

    let second = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await;
    assert!(matches!(second, Err(Error::InvalidSpawn(_))), "got: {:?}", second.err());

    first.address().send(Signal::Interrupt).await.unwrap();
    first.join().await.unwrap();
    let after = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await;
    assert!(matches!(after, Err(Error::InvalidSpawn(_))), "got: {:?}", after.err());
    drop(mailbox);
    let err = harness.send(first.address(), text("late")).await.unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn runtime_stamps_the_sender() {
    let harness = Harness::builder().build();
    let mut handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let address = handle.address();
    let sender = Cx::for_test(&harness);

    harness.send(address, text("from outside")).await.unwrap();
    sender.send(address, text("from an agent")).await.unwrap();
    address.send(Signal::Interrupt).await.unwrap();

    let senders = handle.join().await.unwrap().text();
    assert_eq!(senders, format!("none,{}", sender.agent_id()));
    harness.shutdown().await;
}

#[tokio::test]
async fn request_is_answered_by_reply_without_entering_the_inbox() {
    let harness = Harness::builder().build();
    let responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    let mut requester = harness
        .spawn(agent(Requester { to: responder.address().clone() }))
        .prompt("")
        .execute()
        .await
        .unwrap();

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
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let cx = session.cx();
        cx.request(&cx.address_of(cx.agent_id()), text("ping"), Duration::MAX).await?;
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
        async move { endpoint.request(&endpoint.address(), text("ping"), Duration::MAX).await }
    });
    let Signal::Deliver(d) = endpoint.recv().await else { panic!("expected the request") };
    endpoint.reply(&d, text(&format!("re: {}", d.text()))).await.unwrap();
    assert_eq!(request.await.unwrap().unwrap().text(), "re: ping");
    harness.shutdown().await;
}

/// Finishes once told to, leaving its inbox unread.
struct FinishWhenTold(Arc<tokio::sync::Notify>);

#[async_trait]
impl Policy for FinishWhenTold {
    async fn run(&self, _session: Session) -> Result<Arc<Message>> {
        self.0.notified().await;
        Ok(Arc::new(Message::assistant("")))
    }
}

/// Every event the subscription yields until it ends.
async fn received(events: Events) -> Vec<Arc<dyn Event>> {
    events.collect().await
}

#[tokio::test]
async fn deliveries_left_unread_are_reported_before_the_agent_finishes() {
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let main = harness.endpoint();
    let told = Arc::new(tokio::sync::Notify::new());
    let mut handle = harness.spawn(agent(FinishWhenTold(told.clone()))).execute().await.unwrap();
    let to = handle.address().clone();
    main.send(&to, text("unread")).await.unwrap();
    to.send(Signal::Interrupt).await.unwrap();
    // The request is queued when first polled, before the agent is told to finish.
    let request = main.request(&to, text("unanswered"), Duration::MAX);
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
        .filter_map(|e| e.as_any().downcast_ref::<DeliveryDropped>())
        .map(|d| (d.from, d.correlation.is_some(), d.reason))
        .collect();
    let main_id = Some(main.id());
    assert_eq!(
        dropped,
        [(main_id, false, DropReason::Finished), (main_id, true, DropReason::Finished)]
    );
    assert!(mine.last().unwrap().as_any().is::<AgentFinished>(), "AgentFinished comes last");
}

#[tokio::test]
async fn deliveries_left_in_a_dropped_mailbox_are_reported() {
    let harness = Harness::builder().build();
    let rx = harness.subscribe();
    let mailbox = harness.mailbox();
    let id = mailbox.id();
    harness.send(&mailbox.address(), text("never read")).await.unwrap();
    drop(mailbox);
    harness.shutdown().await;

    let dropped: Vec<_> = received(rx)
        .await
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<DeliveryDropped>())
        .map(|d| (d.agent, d.from, d.reason))
        .collect();
    assert_eq!(dropped, [(id, None, DropReason::Finished)]);
}

/// Discards every delivery until interrupted.
struct DiscardAll;

#[async_trait]
impl Policy for DiscardAll {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        while let Ok(Signal::Deliver(d)) = session.next_signal().await {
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
    let to = mailbox.address();
    let gave_up = main.request(&to, text("early"), Duration::from_millis(10)).await;
    assert!(matches!(gave_up, Err(Error::TimedOut)), "got: {gave_up:?}");
    main.send(&to, text("note")).await.unwrap();

    let mut handle = harness.spawn(agent(DiscardAll)).inbox(&mailbox).execute().await.unwrap();
    let asked = main.request(&to, text("question"), Duration::from_secs(30)).await;
    assert!(matches!(asked, Err(Error::ErrorReply(_))), "answered at once: {asked:?}");
    to.send(Signal::Interrupt).await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let dropped: Vec<_> = received(rx)
        .await
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<DeliveryDropped>())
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
    let journal = harness_testing::MemoryJournal::new();
    journal.fail_after(0);
    let harness = Harness::builder().journal(journal).build();
    let rx = harness.subscribe();
    let mailbox = harness.mailbox();
    harness.send(&mailbox.address(), text("never read")).await.unwrap();
    let spawn = harness.spawn(agent(Recorder)).inbox(&mailbox).execute().await;
    assert!(matches!(spawn, Err(Error::Journal(_))), "got: {:?}", spawn.err());
    harness.shutdown().await;

    let dropped: Vec<_> = received(rx)
        .await
        .iter()
        .filter_map(|e| e.as_any().downcast_ref::<DeliveryDropped>())
        .map(|d| (d.agent, d.reason))
        .collect();
    assert_eq!(dropped, [(mailbox.id(), DropReason::Finished)]);
}

#[tokio::test]
async fn cancelling_the_requester_ends_the_wait() {
    let harness = Harness::builder().build();
    let silent = harness.mailbox();
    let mut requester = harness
        .spawn(agent(Requester { to: silent.address() }))
        .prompt("")
        .execute()
        .await
        .unwrap();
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
    let mut responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    harness.send(responder.address(), text("no reply wanted")).await.unwrap();

    let result = responder.join().await;
    assert!(matches!(result, Err(Error::NoReplyTo)), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn wait_for_signal_resolves_on_a_queued_signal_without_consuming_it() {
    for signal in ["delivery", "interrupt"] {
        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let address = harness.address_of(cx.agent_id());

        let idle = tokio::time::timeout(Duration::from_millis(20), cx.wait_for_signal()).await;
        assert!(idle.is_err(), "an empty inbox has no signal");

        let waiter = tokio::spawn({
            let cx = cx.clone();
            async move { cx.wait_for_signal().await }
        });
        tokio::task::yield_now().await;
        match signal {
            "delivery" => harness.send(&address, text("hi")).await.unwrap(),
            _ => address.send(Signal::Interrupt).await.unwrap(),
        }
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap_or_else(|_| panic!("a queued {signal} must wake the waiter"))
            .unwrap()
            .unwrap();

        tokio::time::timeout(Duration::from_millis(100), cx.wait_for_signal())
            .await
            .unwrap_or_else(|_| panic!("the {signal} is still queued"))
            .unwrap();
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn delivery_to_an_unknown_or_finished_agent_fails() {
    let harness = Harness::builder().build();
    let stranger = AgentId::new();
    let err = harness.address_of(stranger).send(Signal::Interrupt).await.unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(id) if id == stranger), "got: {err:?}");

    let mut handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let address = handle.address().clone();
    address.send(Signal::Interrupt).await.unwrap();
    handle.join().await.unwrap();
    let err = harness.send(&address, text("too late")).await.unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn dropping_the_handle_leaves_the_agent_reachable_and_close_does_not() {
    let harness = Harness::builder().build();

    let rx = harness.subscribe();
    let dropped = harness.spawn(agent(Recorder)).execute().await.unwrap();
    let dropped_address = dropped.address().clone();
    drop(dropped);
    harness.send(&dropped_address, text("hi")).await.unwrap();
    dropped_address.send(Signal::Interrupt).await.unwrap();
    harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;

    let closed = harness.spawn(agent(Recorder)).execute().await.unwrap();
    closed.close();
    let err = harness.send(closed.address(), text("hi")).await.unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_handle_does_not_fail_an_in_flight_request() {
    /// Replies after a delay.
    struct SlowResponder;
    #[async_trait]
    impl Policy for SlowResponder {
        async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
            while let Ok(Signal::Deliver(d)) = session.next_signal().await {
                tokio::time::sleep(Duration::from_millis(100)).await;
                session.cx().reply(&d, text("late")).await?;
            }
            Ok(Arc::new(Message::assistant("")))
        }
    }

    /// Requests from `to` and sends the outcome to `done`.
    struct ReportingRequester {
        to: Address,
        done: Mutex<Option<tokio::sync::oneshot::Sender<Result<String>>>>,
    }
    #[async_trait]
    impl Policy for ReportingRequester {
        async fn run(&self, session: Session) -> Result<Arc<Message>> {
            let reply = session.cx().request(&self.to, text("ping"), Duration::MAX).await;
            let reply = reply.map(|d| render_text(d.content()));
            let _ = self.done.lock().unwrap().take().unwrap().send(reply);
            Ok(Arc::new(Message::assistant("")))
        }
    }

    let harness = Harness::builder().build();
    let responder = harness.spawn(agent(SlowResponder)).prompt("").execute().await.unwrap();
    let (done, outcome) = tokio::sync::oneshot::channel();
    let requester =
        ReportingRequester { to: responder.address().clone(), done: Mutex::new(Some(done)) };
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
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        session.next_signal().await?;
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_to_an_agent_that_finishes_without_replying_fails_with_no_reply() {
    let harness = Harness::builder().build();
    let me = harness.endpoint();
    let recipient = harness.spawn(agent(TakeOneAndQuit)).execute().await.unwrap();
    let to = recipient.address();
    let result = me.request(to, text("hello?"), Duration::MAX).await;
    assert!(matches!(result, Err(Error::NoReply(id)) if id == to.id()), "got: {result:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_request_times_out_and_the_late_reply_is_refused() {
    let harness = Harness::builder().build();
    let silent = harness.endpoint();
    let cx = Cx::for_test(&harness);
    let result = cx.request(&silent.address(), text("hello?"), Duration::from_millis(20)).await;
    assert!(matches!(result, Err(Error::TimedOut)), "got: {result:?}");
    let Signal::Deliver(request) = silent.recv().await else { panic!("expected the request") };
    let late = silent.reply(&request, text("sorry")).await;
    assert!(matches!(late, Err(Error::RequestWithdrawn)), "got: {late:?}");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_endpoint_requests_from_agents_and_receives_their_sends() {
    let harness = Harness::builder().build();
    let main = harness.endpoint();
    let responder = harness.spawn(agent(Responder)).execute().await.unwrap();
    let reply = main.request(responder.address(), text("ping"), Duration::MAX).await.unwrap();
    assert_eq!((reply.text(), reply.from()), ("re: ping".to_string(), Some(responder.id())));

    let cx = Cx::for_test(&harness);
    cx.send(&main.address(), text("note")).await.unwrap();
    let Signal::Deliver(note) = main.recv().await else { panic!("expected a delivery") };
    assert_eq!((note.text(), note.from()), ("note".to_string(), Some(cx.agent_id())));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_reply_fails_the_request_with_its_message() {
    let harness = Harness::builder().build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let to = answerer.address();
    let ask = asker.request(&to, text("q"), Duration::from_secs(3));
    let answer = async {
        let Signal::Deliver(request) = answerer.recv().await else { panic!("expected a request") };
        answerer.reply_error(&request, "cannot answer").await.unwrap();
    };
    let (result, ()) = tokio::join!(ask, answer);
    assert!(matches!(result, Err(Error::ErrorReply(m)) if m == "cannot answer"));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_shows_its_recipient_when_the_requester_stops_waiting() {
    let harness = Harness::builder().build();
    let (asker, answerer) = (harness.endpoint(), harness.endpoint());
    let result = asker.request(&answerer.address(), text("q"), Duration::from_millis(10)).await;
    assert!(matches!(result, Err(Error::TimedOut)));
    let Signal::Deliver(request) = answerer.recv().await else { panic!("expected a request") };
    assert!(request.is_withdrawn());
    request.withdrawn().await;

    harness.send(&answerer.address(), text("note")).await.unwrap();
    let Signal::Deliver(note) = answerer.recv().await else { panic!("expected a delivery") };
    assert!(!note.is_withdrawn(), "only requests can be withdrawn");
    harness.shutdown().await;
}
