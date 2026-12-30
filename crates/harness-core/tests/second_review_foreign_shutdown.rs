//! A model call that fails with the end of another harness.

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use common::SOON;
use common::looping;
use common::provider;
use harness_core::Agent;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Outcome;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_testing::MemoryJournal;
use harness_testing::Step;

/// Asks an agent of a harness of its own whether a call may be made.
struct Screens(Harness);

#[async_trait]
impl Middleware<ModelCall> for Screens {
    async fn handle(
        &self,
        req: ModelCallReq,
        next: Next<ModelCall>,
    ) -> harness_core::Result<Outcome> {
        self.0.spawn(looping([Step::text("fine")])).prompt("ok?").execute().await?.join().await?;
        next.run(req).await
    }
}

/// `Error::ShutDown`: "The harness has been shut down: it accepts no new agents, and an agent it
/// stopped finishes with this error." This agent's harness runs on, and stopped nothing. Another
/// agent's `Cancelled` or `Interrupted` fails the call with `Error::Failed`, and a tool's
/// `ShutDown` is its result.
#[tokio::test]
async fn an_agent_does_not_finish_as_shut_down_when_another_harness_was() {
    let screening = Harness::builder(Arc::new(MemoryJournal::new())).build();
    screening.shutdown().await;
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let agent = Agent::new(provider([Step::text("hello")]), Arc::new(common::ToolLoop))
        .layer_model(Arc::new(Screens(screening)));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let joined = tokio::time::timeout(SOON, handle.join()).await.unwrap();
    assert!(matches!(joined, Err(Error::Failed(_))), "it finished with {joined:?}");
}
