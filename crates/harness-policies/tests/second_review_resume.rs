//! A service whose inner policy judges replies, stopped before the judgement was journaled.

mod common;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use common::Model;
use common::journal_of;
use common::says;
use common::turns;
use harness_core::Agent;
use harness_core::Event;
use harness_core::Harness;
use harness_core::ModelRequest;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::text_content;
use harness_policies::ServeEnd;
use harness_policies::Served;
use harness_policies::Service;
use harness_policies::StructuredOutput;
use harness_testing::MemoryJournal;

const GUARD: Duration = Duration::from_secs(10);

/// Replies with no JSON until it is told that its reply was rejected.
fn wrong_then_right(request: &ModelRequest) -> (harness_core::Content, StopReason) {
    match request.messages.iter().any(|m| m.text().contains("could not be used")) {
        false => says("Sure! The numbers are one and two.", StopReason::EndTurn),
        true => says("[1, 2]", StopReason::EndTurn),
    }
}

fn agent(model: Arc<Model>) -> Agent {
    let numbers = StructuredOutput::<Vec<u32>>::new(turns(), NonZeroU32::new(3).unwrap());
    Agent::new(model, Arc::new(Service::new(Arc::new(numbers))))
}

#[tokio::test]
async fn a_reply_the_inner_policy_rejects_is_no_answer_after_a_crash() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let handle = harness.spawn(agent(Model::new(wrong_then_right))).execute().await.unwrap();
    let delivery = harness.endpoint().send(handle.id(), text_content("two numbers")).unwrap();
    handle.close_inbox();
    let whole = tokio::time::timeout(GUARD, handle.join()).await.unwrap().unwrap();
    assert_eq!(whole.text(), "[1, 2]");
    harness.shutdown().await;

    // The process stopped once the first reply was journaled.
    let records = journal.records();
    let is_reply = |event: &Event| matches!(event, Event::MessageAppended(m) if m.message.role == Role::Assistant);
    let end = records.iter().position(|r| is_reply(&r.event)).unwrap();
    let journal = journal_of(&records[..=end]).await;
    let harness = Harness::builder(journal.clone()).build();
    let model = Model::new(wrong_then_right);
    let handle = harness.resume(handle.id(), agent(model.clone())).execute().await.unwrap();
    handle.close_inbox();
    let answer = tokio::time::timeout(GUARD, handle.join()).await.unwrap().unwrap();
    harness.shutdown().await;

    let records = journal.records();
    let served: Vec<Served> = records.iter().filter_map(|r| r.custom()?.ok()).collect();
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].deliveries, [delivery]);
    assert!(matches!(served[0].end, ServeEnd::Answered { .. }));
    assert_eq!(answer.text(), "[1, 2]", "after {} model calls", model.calls());
}
