use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_policies::Chat;
use harness_policies::StructuredOutput;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

/// Finishes at once with the `Start` of its history, as text.
struct ReportStart;

#[async_trait]
impl Policy for ReportStart {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        let start = format!("{:?}", harness_policies::start(&session));
        Ok(Arc::new(Message::assistant(start)))
    }
}

fn report() -> Agent {
    Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ReportStart))
}

/// The text `handle`'s agent finished with.
async fn finished(handle: Result<AgentHandle>) -> String {
    handle.unwrap().join().await.unwrap().text()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_tells_instructions_answers_and_restored_input_apart() {
    let harness = Harness::builder().journal(Arc::new(MemoryJournal::new())).build();
    assert_eq!(finished(harness.spawn(report()).execute().await).await, "Nothing");

    let mut instructed = harness.spawn(report().instructions("be brief")).execute().await.unwrap();
    assert_eq!(instructed.join().await.unwrap().text(), "Nothing");
    let resumed = harness.spawn(report()).resume_from(instructed.id()).execute().await;
    assert_eq!(finished(resumed).await, "Nothing", "a resume restores only the instructions");

    let mut prompted = harness.spawn(report()).prompt("go").execute().await.unwrap();
    assert_eq!(prompted.join().await.unwrap().text(), "Unanswered { restored: false }");
    let resumed = harness.spawn(report()).resume_from(prompted.id()).execute().await;
    assert_eq!(finished(resumed).await, "Unanswered { restored: true }");
    let resumed = harness.spawn(report()).resume_from(prompted.id()).prompt("again");
    assert_eq!(finished(resumed.execute().await).await, "Unanswered { restored: false }");

    let chat = Agent::new(Arc::new(ScriptedProvider::new([Step::text("done")])), Arc::new(Chat));
    let mut answered = harness.spawn(chat).prompt("go").execute().await.unwrap();
    answered.join().await.unwrap();
    let resumed = harness.spawn(report()).resume_from(answered.id()).execute().await;
    assert!(finished(resumed).await.starts_with("Answered("));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_and_structured_output_need_a_prompt_besides_instructions() {
    let harness = Harness::builder().build();
    let policies: [Arc<dyn Policy>; 2] =
        [Arc::new(Chat), Arc::new(StructuredOutput::<serde_json::Value>::new())];
    for policy in policies {
        let provider = Arc::new(ScriptedProvider::new([Step::text("{}")]));
        let agent = Agent::new(provider.clone(), policy).instructions("be brief");
        let result = harness.spawn(agent).execute().await.unwrap().join().await;
        assert!(
            matches!(&result, Err(Error::Policy(m)) if m.ends_with("needs a prompt; the history holds only instructions")),
            "{result:?}"
        );
        assert_eq!(provider.calls(), 0);
    }
    harness.shutdown().await;
}
