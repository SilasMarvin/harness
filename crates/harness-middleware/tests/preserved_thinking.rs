//! Conversations with a model whose reasoning is bound to what came before it go on whatever the
//! middleware does to the history and the requests, and when the agent is resumed.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::Block;
use harness_core::Custom;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Role;
use harness_core::text_content;
use harness_middleware::LowerBlocks;
use harness_middleware::Retry;
use harness_middleware::SUMMARY_INSTRUCTIONS;
use harness_middleware::SchemaValidation;
use harness_middleware::Summarize;
use harness_middleware::SummarizeOptions;
use harness_middleware::TurnLimit;
use harness_middleware::TurnWarning;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::PreservedThinking;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

fn chat() -> Arc<Chat> {
    Arc::new(Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(8),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::MIN,
    }))
}

fn note() -> Block {
    Block::Custom(Custom::new("test.note", json!({})).unwrap())
}

/// Runs an agent that `layered` adds to and that is resumed twice, and returns how many reasoning
/// blocks the provider was sent back, and the history at the end. Each run is two turns, a call and
/// an answer. Before the first the agent said something the model did not.
async fn converse(layered: impl Fn(Agent) -> Agent) -> (usize, Vec<Arc<Message>>) {
    let call = |id: &str| Step::tool_use(id, "echo", json!({"text": "hi"})).text_before("I look.");
    let steps = ["a", "b", "c"].into_iter().flat_map(|id| {
        let overloaded = harness_core::ProviderErrorKind::Overloaded;
        let overloaded = harness_core::ProviderError::new(overloaded, "later");
        [call(id), Step::provider_error(overloaded), Step::text("Noted.")]
    });
    let provider = Arc::new(PreservedThinking::new(Arc::new(ScriptedProvider::new(steps))));
    let wait = Duration::from_millis(1);
    let harness = Harness::builder(Arc::new(MemoryJournal::new()))
        .layer_model(Arc::new(Retry::new(NonZeroU32::MAX, wait, wait)))
        .layer_tool(Arc::new(SchemaValidation::new()))
        .build();
    let agent = || {
        let agent = Agent::new(provider.clone(), chat()).instructions("Be brief.");
        layered(agent.tool(Arc::new(EchoTool)))
    };
    let prompt = || {
        let content = vec![Block::text("word ".repeat(600)), note()];
        vec![Arc::new(Message::new(Role::User, content))]
    };
    let mut handle = harness.spawn(agent()).seed(prompt()).execute().await.unwrap();
    handle.join().await.unwrap();
    for _ in 0..2 {
        handle = harness.resume(handle.id(), agent()).seed(prompt()).execute().await.unwrap();
        handle.join().await.unwrap();
    }
    harness.shutdown().await;
    (provider.checked(), handle.snapshot().history.to_vec())
}

fn lowers_notes(agent: Agent) -> Agent {
    let lower = |block: &Block| block.as_custom().map(|_| text_content("[a note]"));
    agent.layer_model(Arc::new(LowerBlocks::new(lower)))
}

#[tokio::test]
async fn a_warned_agent_goes_on() {
    let warned = |agent: Agent| {
        let warning = TurnWarning::new(6, 5, |left| format!("{left} left"));
        lowers_notes(agent)
            .layer_model(Arc::new(TurnLimit::new(6)))
            .layer_context(Arc::new(warning))
    };
    let (checked, history) = converse(warned).await;
    assert!(checked > 0);
    assert_eq!(history.iter().filter(|m| m.text().ends_with(" left")).count(), 5);
}

/// The messages a summary keeps were written after the ones it replaced.
#[tokio::test]
async fn a_summarized_agent_goes_on() {
    let summarized = |agent: Agent| {
        let summary = Step::text("So far, words.");
        lowers_notes(agent).layer_context(Arc::new(Summarize::new(SummarizeOptions {
            provider: Arc::new(ScriptedProvider::new([summary.clone(), summary])),
            trigger_tokens: 1_000,
            // The latest prompt and the reply before it.
            keep_recent_tokens: 760,
            params: ModelParams::new(),
            max_input_bytes: None,
            max_summary_bytes: 4_096,
            timeout: Duration::from_secs(5),
            instructions: SUMMARY_INSTRUCTIONS.into(),
        })))
    };
    let (checked, history) = converse(summarized).await;
    assert!(checked > 0);
    assert!(history[1].text().starts_with("[Summary"), "{history:#?}");
    assert_eq!(history[2].role, Role::Assistant, "it keeps a reply: {history:#?}");
}

/// The text the model wrote between two reasoning blocks changes in the request, so the second
/// cannot go back with it.
#[tokio::test]
async fn an_agent_whose_replies_are_rewritten_goes_on() {
    let rewritten = |agent: Agent| {
        let lower = |block: &Block| {
            let said = block.as_text().is_some_and(|text| text.text == "I look.");
            (said || block.as_custom().is_some()).then(|| text_content("[left out]"))
        };
        agent.layer_model(Arc::new(LowerBlocks::new(lower)))
    };
    let (checked, _) = converse(rewritten).await;
    assert!(checked > 0);
}
