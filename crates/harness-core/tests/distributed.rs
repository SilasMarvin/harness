//! Agents in different simulated processes: one harness per [`Network`] node, sharing nothing but
//! the network and, where noted, a journal. Every signal between nodes crosses as JSON.

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Address;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::Signal;
use harness_core::Text;
use harness_testing::MemoryJournal;
use harness_testing::Network;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::text_of;
use serde::Deserialize;
use serde::Serialize;

fn text(t: &str) -> Content {
    vec![Box::new(Text { text: t.into() })]
}

fn agent(policy: impl Policy + 'static) -> Agent {
    Agent::new(ScriptedProvider::new(Vec::new()), Arc::new(policy))
}

fn node(network: &Arc<Network>) -> Harness {
    Harness::builder().router(network.node()).build()
}

/// Records `<sender>:<text>` for each delivery until interrupted or closed.
struct Recorder;

#[async_trait]
impl Policy for Recorder {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let mut seen = Vec::new();
        while let Ok(Signal::Deliver(d)) = session.next_signal().await {
            let from = d.from().map_or_else(|| "none".to_string(), |id| id.to_string());
            seen.push(format!("{from}:{}", text_of(d.content())));
        }
        Ok(Arc::new(Message::assistant(seen.join(","))))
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

/// Waits until interrupted or closed.
struct WaitForSignal;

#[async_trait]
impl Policy for WaitForSignal {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        while let Ok(Signal::Deliver(_)) = session.next_signal().await {}
        Ok(Arc::new(Message::assistant("")))
    }
}

#[tokio::test]
async fn a_delivery_crosses_nodes_with_its_sender() {
    let network = Network::new();
    let (a, b) = (node(&network), node(&network));
    let recorder = b.spawn(agent(Recorder)).prompt("").execute().await.unwrap();
    let remote = a.address_of(recorder.id());
    let sender = Cx::for_test(&a);

    a.send(&remote, text("from outside")).await.unwrap();
    sender.send(&remote, text("from an agent")).await.unwrap();
    remote.send(Signal::Interrupt).await.unwrap();

    let seen = recorder.join().await.unwrap().text();
    assert_eq!(seen, format!("none:from outside,{}:from an agent", sender.agent_id()));
    assert_eq!(network.frames().len(), 3, "every signal crossed as JSON");
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn a_request_is_answered_across_nodes() {
    let network = Network::new();
    let (a, b) = (node(&network), node(&network));
    let responder = b.spawn(agent(Responder)).prompt("").execute().await.unwrap();
    let to = a.address_of(responder.id());
    let requester = a.spawn(agent(Requester { to })).prompt("").execute().await.unwrap();

    let out = tokio::time::timeout(Duration::from_secs(3), requester.join())
        .await
        .expect("request must complete")
        .unwrap();
    assert_eq!(out.text(), format!("{}|re: ping", responder.id()));
    assert_eq!(network.frames().len(), 2, "the request and the reply");
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn a_mailbox_reserved_on_one_node_queues_signals_from_another() {
    let network = Network::new();
    let (a, b) = (node(&network), node(&network));
    let mailbox = b.mailbox().unwrap();
    let remote = a.address_of(mailbox.id());
    a.send(&remote, text("early")).await.unwrap();
    remote.send(Signal::Interrupt).await.unwrap();

    let handle = b.spawn(agent(Recorder)).prompt("").inbox(mailbox).execute().await.unwrap();
    assert_eq!(handle.join().await.unwrap().text(), "none:early");
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn delivery_to_an_agent_that_finished_on_another_node_fails() {
    let network = Network::new();
    let (a, b) = (node(&network), node(&network));
    let handle = b.spawn(agent(WaitForSignal)).prompt("").execute().await.unwrap();
    let remote = a.address_of(handle.id());
    remote.send(Signal::Interrupt).await.unwrap();
    handle.join().await.unwrap();

    let err = a.send(&remote, text("too late")).await.unwrap_err();
    assert!(matches!(err, Error::UnknownAgent(id) if id == remote.id()), "got: {err:?}");
    a.shutdown().await;
    b.shutdown().await;
}

/// A block type the core does not know about.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pin {
    lat: f64,
    lon: f64,
}

#[typetag::serde(name = "distributed_pin")]
impl Block for Pin {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn clone_box(&self) -> Box<dyn Block> {
        Box::new(self.clone())
    }
}

/// Returns the first delivery's `Pin` as `<lat>,<lon>`.
struct PinReader;

#[async_trait]
impl Policy for PinReader {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let Signal::Deliver(d) = session.next_signal().await? else {
            return Err(Error::Tool("expected a delivery".into()));
        };
        let pin = d.content()[0].as_any().downcast_ref::<Pin>().expect("a Pin");
        Ok(Arc::new(Message::assistant(format!("{},{}", pin.lat, pin.lon))))
    }
}

#[tokio::test]
async fn a_custom_block_crosses_nodes_as_its_own_type() {
    let network = Network::new();
    let (a, b) = (node(&network), node(&network));
    let reader = b.spawn(agent(PinReader)).prompt("").execute().await.unwrap();
    let pin: Content = vec![Box::new(Pin { lat: 51.5, lon: -0.1 })];
    a.send(&a.address_of(reader.id()), pin).await.unwrap();

    assert_eq!(reader.join().await.unwrap().text(), "51.5,-0.1");
    assert!(network.frames()[0].contains("\"type\":\"distributed_pin\""));
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn an_agent_id_is_live_on_at_most_one_node() {
    let network = Network::new();
    let journal = MemoryJournal::new();
    let a = Harness::builder().router(network.node()).journal(journal.clone()).build();
    let b = Harness::builder().router(network.node()).journal(journal.clone()).build();
    let running = a.spawn(agent(WaitForSignal)).prompt("").execute().await.unwrap();

    let result = b.spawn(agent(WaitForSignal)).resume_from(running.id()).execute().await;
    assert!(
        matches!(result, Err(Error::DuplicateAgent(id)) if id == running.id()),
        "got: {:?}",
        result.err()
    );
    running.close();
    running.join().await.unwrap();
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn an_agent_resumes_on_another_node_from_a_shared_journal() {
    let network = Network::new();
    let journal = MemoryJournal::new();
    let a = Harness::builder().router(network.node()).journal(journal.clone()).build();
    let b = Harness::builder().router(network.node()).journal(journal.clone()).build();
    let chat = |steps| Agent::new(ScriptedProvider::new(steps), Arc::new(OneCall));

    let first = a.spawn(chat(vec![Step::text("one")])).prompt("go").execute().await.unwrap();
    let id = first.id();
    first.join().await.unwrap();

    let provider = ScriptedProvider::new(vec![Step::text("two")]);
    let agent = Agent::new(provider.clone(), Arc::new(OneCall));
    let resumed = b.spawn(agent).resume_from(id).execute().await.unwrap();
    assert_eq!(resumed.id(), id);
    resumed.join().await.unwrap();

    let seen: Vec<String> = provider.requests()[0].messages.iter().map(|m| m.text()).collect();
    assert_eq!(seen, vec!["go", "one"]);
    a.shutdown().await;
    b.shutdown().await;
}

/// Makes one model call and returns its message.
struct OneCall;

#[async_trait]
impl Policy for OneCall {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        Ok(session.step(session.build_request()).await?.message)
    }
}
