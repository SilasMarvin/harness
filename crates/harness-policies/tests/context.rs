use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::NoopJournal;
use harness_core::middleware::*;
use harness_core::*;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
use harness_testing::ScriptedProvider;

struct CountPreparation(Arc<std::sync::atomic::AtomicUsize>);
#[async_trait]
impl Middleware<ContextUpdate> for CountPreparation {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        next.run(input).await
    }
}
#[tokio::test]
async fn every_reference_policy_runs_context_layers_before_sampling() {
    let policies: Vec<Arc<dyn Policy>> = vec![
        Arc::new(harness_policies::Chat::new(turns())),
        Arc::new(harness_policies::Service::new(Arc::new(harness_policies::Chat::new(turns())))),
        Arc::new(harness_policies::Collaborative::new(turns())),
        Arc::new(harness_policies::StructuredOutput::<serde_json::Value>::new(
            turns(),
            NonZeroU32::new(3).unwrap(),
        )),
    ];
    for policy in policies {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let provider = Arc::new(ScriptedProvider::new([harness_testing::Step::text("{}")]));
        let handle = harness
            .spawn(
                Agent::new(provider.clone(), policy)
                    .layer_context(Arc::new(CountPreparation(count.clone()))),
            )
            .prompt("question")
            .execute()
            .await
            .unwrap();
        handle.close_inbox();
        handle.join().await.unwrap();
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(provider.calls(), 1);
        harness.shutdown().await;
    }
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
