//! Promises of core that a fourth review found broken.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use common::ONE;
use common::SOON;
use common::brief_history;
use common::calls;
use common::ok_tool;
use common::policy;
use common::provider;
use common::tool;
use futures::FutureExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Block;
use harness_core::CustomBlock;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Message;
use harness_core::Record;
use harness_core::ToolSet;
use harness_core::ToolValue;
use harness_core::event::Custom;
use harness_core::event::MessageAppended;
use harness_testing::MemoryJournal;
use harness_testing::Step;
use serde::Deserialize;
use serde::Serialize;
use tokio::time::timeout;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Source {
    url: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Citation(Source);

impl CustomBlock for Citation {
    const TAG: &'static str = "fourth_review.citation";
}

#[test]
fn a_custom_block_that_wraps_a_struct_parses_back() {
    let citation = Citation(Source { url: "https://example.com".into() });
    let block = Block::custom(&citation).unwrap();
    let read = block.as_custom().unwrap().parse::<Citation>().unwrap();
    assert_eq!(read.map_err(|e| e.to_string()), Ok(citation));
}

/// A journal whose lease on its agents another process has taken: once an agent runs, every append
/// of it fails with the error a stale resume does.
struct Fenced(Arc<MemoryJournal>);

#[async_trait]
impl Journal for Fenced {
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error> {
        match &*events[0] {
            Event::AgentSpawned(_) => self.0.append(events).await,
            event => Err(Error::StaleResume(event.agent().unwrap())),
        }
    }
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        self.0.load(agent)
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>> {
        self.0.agents()
    }
}

#[tokio::test]
async fn a_failed_write_is_a_journal_error_whatever_the_journal_failed_with() {
    let harness = Harness::builder(Arc::new(Fenced(Arc::default()))).build();
    let (tell, mut told) = tokio::sync::mpsc::unbounded_channel();
    let pushes = policy(move |session| {
        let tell = tell.clone();
        async move {
            let failed = session.push(Message::user("more")).await.unwrap_err();
            tell.send(failed.clone()).unwrap();
            Err(failed)
        }
        .boxed()
    });
    let handle = harness.spawn(Agent::new(provider([]), pushes)).execute().await.unwrap();
    let joined = handle.join().await.unwrap_err();
    let pushed = told.recv().await.unwrap();
    assert!(matches!(pushed, Error::Journal(_)), "push: {pushed:?}");
    assert!(matches!(joined, Error::Journal(_)), "join: {joined:?}");
}

#[tokio::test]
async fn every_call_a_dropped_dispatch_leaves_is_answered_before_the_next_operation() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let parks = tool("parks", |_, cx| {
        async move {
            cx.parked(std::future::pending::<()>()).await?;
            Ok(ToolValue::text("approved"))
        }
        .boxed()
    });
    let gives_up = policy(|session| {
        async move {
            let request = session.build_request().await?;
            let reply = session.call(request).await?;
            assert_eq!(reply.tool_uses().len(), 1);
            let dispatch = session.dispatch(ONE);
            assert!(common::drop_after(20, dispatch).await.is_none());
            session.push(Message::user("it took too long")).await?;
            let request = session.build_request().await?;
            Ok(session.call(request).await?.message)
        }
        .boxed()
    });
    let steps = [calls("parks", &["a"]), Step::text("done")];
    let agent = Agent::new(provider(steps), gives_up).tool(parks).keep_parked_calls();
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let joined = handle.join().await;
    let history = brief_history(&common::journaled(&journal, handle.id()).await);
    assert!(joined.is_ok(), "{joined:?}, {history:?}");
}

#[tokio::test]
async fn a_shutdown_does_not_wait_for_an_invoked_call_a_caller_holds() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let leaked = Arc::new(Mutex::new(None::<Cx>));
    let slot = leaked.clone();
    let lends = policy(move |session| {
        let slot = slot.clone();
        async move {
            *slot.lock().unwrap() = Some(session.cx().clone());
            session.cx().cancel_token().cancelled().await;
            Err(Error::Cancelled)
        }
        .boxed()
    });
    let agent = Agent::new(provider([]), lends).tool(ok_tool());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let cx = loop {
        tokio::task::yield_now().await;
        if let Some(cx) = leaked.lock().unwrap().clone() {
            break cx;
        }
    };
    let waits = tool("waits", |_, _| std::future::pending().boxed());
    let tools = Arc::new(ToolSet::new(vec![waits]).unwrap());
    let mut held = Box::pin(cx.invoke_tool(tools, "waits", serde_json::json!({})));
    assert!(futures::poll!(&mut held).is_pending());
    // Kept, but not polled again.
    let shut = timeout(SOON, harness.shutdown()).await;
    drop(held);
    assert!(shut.is_ok(), "the shutdown waited for the held call");
    assert!(handle.join().await.is_err());
}

#[test]
fn a_history_of_two_agents_records_is_refused_whatever_the_records_are() {
    let record = |seq, event| Record { seq, ts_millis: 0, event: Arc::new(event) };
    let appended = Event::MessageAppended(MessageAppended {
        agent: AgentId::new(),
        message: Arc::new(Message::user("go")),
        usage: None,
        stop: None,
    });
    let of_another = Event::Custom(Custom {
        agent: AgentId::new(),
        kind: "fourth_review.note".into(),
        data: serde_json::json!({}),
        durable: true,
    });
    let history = harness_core::history([record(0, appended), record(1, of_another)]);
    assert!(matches!(history, Err(Error::Journal(_))), "{history:?}");
}
