//! Agent messaging: identity, routing, sender attribution, request/reply, and inbox waiting.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Address;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::Harness;
use harness_core::LocalRouter;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Router;
use harness_core::Session;
use harness_core::Signal;
use harness_core::Text;
use harness_testing::ScriptedProvider;
use harness_testing::text_of;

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
            let reply = format!("re: {}", text_of(d.content()));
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
        let reply = session.cx().request(&self.to, text("ping")).await?;
        if session.try_signal().is_some() {
            return Err(Error::Tool("the reply must not enter the requester's inbox".into()));
        }
        let from = reply.from().expect("replies are attributed");
        Ok(Arc::new(Message::assistant(format!("{from}|{}", text_of(reply.content())))))
    }
}

#[tokio::test]
async fn handle_id_matches_address_id() {
    let harness = Harness::builder().build();

    let fresh = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    assert_eq!(fresh.id(), fresh.address().id());

    let mailbox = harness.mailbox().unwrap();
    let reserved = mailbox.id();
    let adopted = harness.spawn(agent(Recorder)).prompt("").inbox(mailbox).execute().await.unwrap();
    assert_eq!(adopted.id(), reserved);
    assert_eq!(adopted.id(), adopted.address().id());
    harness.shutdown().await;
}

#[tokio::test]
async fn signals_sent_to_a_reserved_mailbox_before_spawn_reach_the_agent() {
    let harness = Harness::builder().build();
    let mailbox = harness.mailbox().unwrap();
    let address = mailbox.address();
    harness.send(&address, text("early")).await.unwrap();
    address.send(Signal::Interrupt).await.unwrap();

    let handle = harness.spawn(agent(Recorder)).prompt("").inbox(mailbox).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "none");
    harness.shutdown().await;
}

#[tokio::test]
async fn runtime_stamps_the_sender() {
    let harness = Harness::builder().build();
    let handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let address = handle.address();
    let sender = Cx::for_test(&harness);

    harness.send(&address, text("from outside")).await.unwrap();
    sender.send(&address, text("from an agent")).await.unwrap();
    address.send(Signal::Interrupt).await.unwrap();

    let senders = handle.join().await.unwrap().text();
    assert_eq!(senders, format!("none,{}", sender.agent_id()));
    harness.shutdown().await;
}

#[tokio::test]
async fn request_is_answered_by_reply_without_entering_the_inbox() {
    let harness = Harness::builder().build();
    let responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    let requester = harness
        .spawn(agent(Requester { to: responder.address() }))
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

/// Requests `ping` from itself on another task, answers it from its inbox, and returns the reply.
struct SelfRequester;

#[async_trait]
impl Policy for SelfRequester {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let cx = session.cx().clone();
        let me = cx.address_of(cx.agent_id());
        let request = tokio::spawn(async move { cx.request(&me, text("ping")).await });
        let Signal::Deliver(d) = session.next_signal().await? else {
            return Err(Error::Tool("expected the request".into()));
        };
        session.cx().reply(&d, text(&format!("re: {}", text_of(d.content())))).await?;
        let reply = request.await.expect("the request task")?;
        Ok(Arc::new(Message::assistant(text_of(reply.content()))))
    }
}

#[tokio::test]
async fn a_request_an_agent_sends_itself_is_not_taken_for_its_reply() {
    let harness = Harness::builder().build();
    let handle = harness.spawn(agent(SelfRequester)).prompt("").execute().await.unwrap();
    let out = tokio::time::timeout(Duration::from_secs(3), handle.join())
        .await
        .expect("request must complete")
        .unwrap();
    assert_eq!(out.text(), "re: ping");
    harness.shutdown().await;
}

#[tokio::test]
async fn cancelling_the_requester_ends_the_wait() {
    let harness = Harness::builder().build();
    let silent = harness.mailbox().unwrap();
    let requester = harness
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
    let responder = harness.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    harness.send(&responder.address(), text("no reply wanted")).await.unwrap();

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

    let handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let address = handle.address();
    address.send(Signal::Interrupt).await.unwrap();
    handle.join().await.unwrap();
    let err = harness.send(&address, text("too late")).await.unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(_)), "got: {err:?}");
    harness.shutdown().await;
}

#[tokio::test]
async fn dropping_the_handle_closes_the_inbox_and_detach_does_not() {
    let harness = Harness::builder().build();

    let dropped = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let dropped_address = dropped.address();
    drop(dropped);
    let err = harness.send(&dropped_address, text("hi")).await.unwrap_err();
    assert!(matches!(err, Error::Closed | Error::UnknownAgent(_)), "got: {err:?}");

    let rx = harness.subscribe();
    let detached = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let detached_address = detached.address();
    detached.detach();
    harness.send(&detached_address, text("hi")).await.unwrap();
    detached_address.send(Signal::Interrupt).await.unwrap();
    harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    harness.shutdown().await;
}

/// Delegates to a [`LocalRouter`] and logs every call.
#[derive(Default)]
struct LoggingRouter {
    local: LocalRouter,
    log: Mutex<Vec<(&'static str, AgentId)>>,
}

#[async_trait]
impl Router for LoggingRouter {
    fn register(&self, id: AgentId, endpoint: Endpoint) -> Result<()> {
        self.log.lock().unwrap().push(("register", id));
        self.local.register(id, endpoint)
    }

    fn unregister(&self, id: AgentId) {
        self.log.lock().unwrap().push(("unregister", id));
        self.local.unregister(id);
    }

    async fn deliver(&self, to: AgentId, signal: Signal) -> Result<()> {
        self.log.lock().unwrap().push(("deliver", to));
        self.local.deliver(to, signal).await
    }
}

#[tokio::test]
async fn a_custom_router_carries_registration_and_delivery() {
    let router = Arc::new(LoggingRouter::default());
    let harness = Harness::builder().router(router.clone()).build();
    let handle = harness.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let id = handle.id();
    let address = handle.address();
    harness.send(&address, text("hi")).await.unwrap();
    address.send(Signal::Interrupt).await.unwrap();
    handle.join().await.unwrap();

    let log = router.log.lock().unwrap().clone();
    assert_eq!(log, vec![("register", id), ("deliver", id), ("deliver", id), ("unregister", id)],);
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
            let reply = session.cx().request(&self.to, text("ping")).await;
            let reply = reply.map(|d| text_of(d.content()));
            let _ = self.done.lock().unwrap().take().unwrap().send(reply);
            Ok(Arc::new(Message::assistant("")))
        }
    }

    let harness = Harness::builder().build();
    let responder = harness.spawn(agent(SlowResponder)).prompt("").execute().await.unwrap();
    let (done, outcome) = tokio::sync::oneshot::channel();
    let requester = ReportingRequester { to: responder.address(), done: Mutex::new(Some(done)) };
    let requester = harness.spawn(agent(requester)).prompt("").execute().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(requester);

    let reply = tokio::time::timeout(Duration::from_secs(3), outcome).await.unwrap().unwrap();
    assert_eq!(reply.unwrap(), "late");
    drop(responder);
    harness.shutdown().await;
}
