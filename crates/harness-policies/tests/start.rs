use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Journal;
use harness_core::Lineage;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::event::AgentSpawned;
use harness_core::event::MessageAppended;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;

/// Finishes at once with the `Start` of its history, as text.
struct ReportStart;

#[async_trait]
impl Policy for ReportStart {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ReportStart".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let start = format!("{:?}", harness_policies::start(session));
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
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    assert_eq!(finished(harness.spawn(report()).execute().await).await, "NoInput");

    let instructed = harness.spawn(report().instructions("be brief")).execute().await.unwrap();
    assert_eq!(instructed.join().await.unwrap().text(), "NoInput");
    let resumed = harness.resume(instructed.id(), report()).execute().await;
    assert_eq!(finished(resumed).await, "NoInput", "a resume restores only the instructions");

    let prompted = harness.spawn(report()).prompt("go").execute().await.unwrap();
    assert_eq!(prompted.join().await.unwrap().text(), "Pending { new_input: true }");
    let resumed = harness.resume(prompted.id(), report()).execute().await;
    assert_eq!(finished(resumed).await, "Pending { new_input: false }");
    let resumed = harness.resume(prompted.id(), report()).prompt("again");
    assert_eq!(finished(resumed.execute().await).await, "Pending { new_input: true }");

    let chat = Agent::new(
        Arc::new(ScriptedProvider::new([Step::text("done")])),
        Arc::new(Chat::new(turns())),
    );
    let answered = harness.spawn(chat).prompt("go").execute().await.unwrap();
    answered.join().await.unwrap();
    let resumed = harness.resume(answered.id(), report()).execute().await;
    assert!(finished(resumed).await.starts_with("Answered("));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_ending_in_a_cut_off_reply_starts_interrupted() {
    let journal = Arc::new(MemoryJournal::new());
    let id = AgentId::new();
    let appended = |message: Message, stop: Option<StopReason>| {
        let message = Arc::new(message);
        Arc::new(Event::from(MessageAppended {
            agent: id,
            message,
            usage: None,
            stop,
            counted: false,
        }))
    };
    let spawned = AgentSpawned {
        agent: id,
        lineage: Lineage::root(),
        policy: "Chat".into(),
        name: None,
        resumed: false,
        after: None,
        tool_use: None,
        lifetime: None,
    };
    journal
        .append(&[
            Arc::new(spawned.into()),
            appended(Message::user("go"), None),
            appended(Message::assistant("par"), Some(StopReason::Interrupted)),
        ])
        .await
        .unwrap();
    let harness = Harness::builder(journal).build();
    assert_eq!(finished(harness.resume(id, report()).execute().await).await, "Interrupted");
    let resumed = harness.resume(id, report()).prompt("again").execute().await;
    assert_eq!(finished(resumed).await, "Pending { new_input: true }");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_and_structured_output_need_a_prompt_besides_instructions() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let policies: [Arc<dyn Policy>; 2] = [
        Arc::new(Chat::new(turns())),
        Arc::new(StructuredOutput::<serde_json::Value>::new(turns(), NonZeroU32::new(3).unwrap())),
    ];
    for policy in policies {
        let provider = Arc::new(ScriptedProvider::new([Step::text("{}")]));
        let agent = Agent::new(provider.clone(), policy).instructions("be brief");
        let result = harness.spawn(agent).execute().await.unwrap().join().await;
        assert!(
            matches!(&result, Err(Error::Failed(m)) if m.ends_with("needs a prompt; the history holds only instructions")),
            "{result:?}"
        );
        assert_eq!(provider.calls(), 0);
    }
    harness.shutdown().await;
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
