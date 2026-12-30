//! Policies resumed from what a crash kept of their run.

mod common;

use std::sync::Arc;

use common::Model;
use common::continuing;
use common::journal_of;
use common::says;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Event;
use harness_core::Harness;
use harness_core::ModelRequest;
use harness_core::Policy;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::StopReason;
use harness_policies::Chat;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;

/// Cut off once, then finished.
fn cut_off_once(request: &ModelRequest) -> (Content, StopReason) {
    match request.messages.iter().any(|m| m.role == Role::Assistant) {
        false => says("par", StopReason::MaxTokens),
        true => says("tial", StopReason::EndTurn),
    }
}

/// Runs `policy` on `prompt`, and returns its agent and its records up to and including the first
/// that `last` holds for.
async fn kept(
    policy: Arc<dyn Policy>,
    model: Arc<Model>,
    last: impl Fn(&Event) -> bool,
) -> (AgentId, Vec<Record>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent = Agent::new(model, policy).tool(Arc::new(EchoTool));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.close_inbox();
    handle.join().await.unwrap();
    harness.shutdown().await;
    let records = journal.records();
    let end = records.iter().position(|r| last(&r.event)).expect("a record to end with");
    (handle.id(), records[..=end].to_vec())
}

/// Resumes `id` from `records` and returns what it finishes with once its inbox is closed.
async fn resumed(
    id: AgentId,
    records: &[Record],
    policy: Arc<dyn Policy>,
    model: Arc<Model>,
) -> Result<String> {
    let harness = Harness::builder(journal_of(records).await).build();
    let agent = Agent::new(model, policy).tool(Arc::new(EchoTool));
    let handle = harness.resume(id, agent).execute().await.unwrap();
    handle.close_inbox();
    let result = handle.join().await.map(|answer| answer.text());
    harness.shutdown().await;
    result
}

fn is_message(event: &Event, role: Role) -> bool {
    matches!(event, Event::MessageAppended(appended) if appended.message.role == role)
}

#[tokio::test]
async fn a_cut_off_reply_is_continued_after_a_crash() {
    let policies: [fn() -> Arc<dyn Policy>; 1] = [|| Arc::new(Chat::new(continuing(1)))];
    for policy in policies {
        let cut_off = |event: &Event| is_message(event, Role::Assistant);
        let (id, records) = kept(policy(), Model::new(cut_off_once), cut_off).await;
        let model = Model::new(cut_off_once);
        let result = resumed(id, &records, policy(), model.clone()).await;
        assert_eq!(result.unwrap(), "tial", "{}", policy().name());
        assert_eq!(model.calls(), 1);
    }
}
