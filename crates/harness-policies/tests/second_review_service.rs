//! Deliveries whose message no history may hold.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::Model;
use common::says;
use common::turns;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Content;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Policy;
use harness_core::Record;
use harness_core::StopReason;
use harness_core::ToolUse;
use harness_core::text_content;
use harness_policies::Chat;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::Serving;
use harness_testing::MemoryJournal;
use serde_json::json;

const GUARD: Duration = Duration::from_secs(10);

/// What an agent forwards when it sends its own reply on.
fn unappendable() -> Content {
    vec![Block::ToolUse(ToolUse { id: "c1".into(), name: "echo".into(), input: json!({}) })]
}

fn service() -> Service {
    Service::new(Arc::new(Chat::new(turns())))
}

async fn started(
    policy: Arc<dyn Policy>,
) -> (Harness, harness_core::AgentHandle, Arc<MemoryJournal>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let model = Model::new(|_| says("answer", StopReason::EndTurn));
    let handle = harness.spawn(Agent::new(model, policy)).execute().await.unwrap();
    (harness, handle, journal)
}

#[tokio::test]
async fn a_delivery_that_cannot_be_appended_does_not_end_the_service() {
    let (harness, handle, _) = started(Arc::new(service())).await;
    let me = harness.endpoint();
    let refused = me.request(handle.id(), unappendable(), GUARD).await.unwrap_err();
    let next = me.request(handle.id(), text_content("hello"), GUARD).await;
    handle.close_inbox();
    let ended = tokio::time::timeout(GUARD, handle.join()).await.unwrap();
    harness.shutdown().await;
    assert!(next.is_ok(), "first: {refused:?}; next: {next:?}; service: {ended:?}");
    assert!(!matches!(refused, Error::NoReply(_)), "{refused:?}");
}

#[tokio::test]
async fn a_serve_whose_delivery_cannot_be_appended_is_reported_as_ended() {
    let (harness, handle, journal) = started(Arc::new(service())).await;
    let me = harness.endpoint();
    let _ = me.request(handle.id(), unappendable(), GUARD).await;
    handle.close_inbox();
    let _ = tokio::time::timeout(GUARD, handle.join()).await.unwrap();
    harness.shutdown().await;
    let records = journal.records();
    let serving = |r: &&Record| r.custom::<Serving>().is_some();
    let served = |r: &&Record| r.custom::<Served>().is_some();
    assert_eq!(records.iter().filter(serving).count(), 1);
    assert_eq!(records.iter().filter(served).count(), 1);
}
