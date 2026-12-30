//! A provider's stream that says how the call ended, and then stays open.

mod common;

use std::sync::Arc;

use common::SOON;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderEvent;
use harness_testing::MemoryJournal;

/// Reports an error on a connection that the server then leaves open.
struct Fails;

impl Provider for Fails {
    fn model(&self) -> &str {
        "fails"
    }
    fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let error = ProviderEvent::Error(ProviderError::stream("overloaded"));
        futures::stream::iter([error]).chain(futures::stream::pending()).boxed()
    }
}

/// `Provider::complete`: "The stream ends with `ProviderEvent::Done` or yields a
/// `ProviderEvent::Error`. Dropping it abandons the call."
#[tokio::test]
async fn a_model_call_fails_once_its_stream_yields_an_error() {
    let harness = Harness::builder(Arc::new(MemoryJournal::new())).build();
    let agent = Agent::new(Arc::new(Fails), Arc::new(common::ToolLoop));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let joined = tokio::time::timeout(SOON, handle.join()).await;
    assert!(joined.is_ok(), "the call still runs {SOON:?} after its stream yielded an error");
    assert!(joined.unwrap().is_err());
}
