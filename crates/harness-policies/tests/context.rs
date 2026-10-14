use std::sync::Arc;

use async_trait::async_trait;
use harness_core::*;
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
    // Only `Service` waits for its inbox to close; `Collaborative` would end before calling the
    // model if its inbox were closed first.
    let policies: Vec<(Arc<dyn Policy>, bool)> = vec![
        (Arc::new(harness_policies::Chat), false),
        (Arc::new(harness_policies::Service::new()), true),
        (Arc::new(harness_policies::Collaborative::new()), false),
        (Arc::new(harness_policies::StructuredOutput::<serde_json::Value>::new()), false),
    ];
    for (policy, close) in policies {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let harness = Harness::builder().build();
        let provider = Arc::new(ScriptedProvider::new([harness_testing::Step::text("{}")]));
        let mut handle = harness
            .spawn(
                Agent::new(provider.clone(), policy)
                    .layer_context(Arc::new(CountPreparation(count.clone()))),
            )
            .prompt("question")
            .execute()
            .await
            .unwrap();
        if close {
            handle.close();
        }
        handle.join().await.unwrap();
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(provider.calls(), 1);
        harness.shutdown().await;
    }
}
