//! What a policy adds to the history and the requests never changes what a model whose reasoning is
//! bound to it had read, also when the agent is resumed.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use harness_core::Agent;
use harness_core::Harness;
use harness_core::Policy;
use harness_core::StopReason;
use harness_core::text_content;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::Collaborative;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::PreservedThinking;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

fn turns() -> Turns {
    let one = NonZeroU32::MIN;
    Turns {
        on_max_tokens: OnMaxTokens::Continue { in_a_row: one, prompt: CONTINUE_PROMPT.into() },
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::MIN,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_policy_goes_on() {
    let attempts = NonZeroU32::new(3).unwrap();
    let structured = || StructuredOutput::<u32>::new(turns(), attempts);
    let policies: [(&str, Arc<dyn Policy>); 4] = [
        ("chat", Arc::new(Chat::new(turns()))),
        ("structured", Arc::new(structured())),
        ("service", Arc::new(Service::new(Arc::new(structured())))),
        ("collaborative", Arc::new(Collaborative::new(turns()))),
    ];
    for (name, policy) in policies {
        let steps = (0..3).flat_map(|i| {
            [
                Step::tool_use(format!("c{i}"), "echo", json!({"text": "hi"})).text_before("so"),
                Step::text("hold on").stop(StopReason::Pause),
                Step::text("cut").stop(StopReason::MaxTokens),
                // Structured output rejects it.
                Step::text("three"),
                Step::text("3"),
            ]
        });
        let provider = Arc::new(PreservedThinking::new(Arc::new(ScriptedProvider::new(steps))));
        let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
        let agent = || {
            let agent = Agent::new(provider.clone(), policy.clone()).instructions("Count.");
            agent.tool(Arc::new(EchoTool))
        };
        let mut id = None;
        for _ in 0..3 {
            let handle = match id {
                None => harness.spawn(agent()).prompt("How many?").execute().await.unwrap(),
                Some(id) => harness.resume(id, agent()).prompt("And now?").execute().await.unwrap(),
            };
            id = Some(handle.id());
            if matches!(name, "service" | "collaborative") {
                let (question, soon) = (text_content("Sure?"), Duration::from_secs(5));
                let _ = harness.endpoint().request(handle.id(), question, soon).await;
                handle.close_inbox();
            }
            handle.join().await.unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(provider.checked() > 0, "{name}");
        harness.shutdown().await;
    }
}
