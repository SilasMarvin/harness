//! Offline customer-path smoke for the harness driver.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use futures::stream;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::Chat;
use harness_core::Content;
use harness_core::Harness;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Request;
use harness_core::StopReason;
use harness_core::Text;
use harness_core::Usage;
use harness_driver::DriverSession;
use harness_driver::WaitOutcome;

struct ScriptedProvider {
    responses: Mutex<VecDeque<String>>,
}

impl ScriptedProvider {
    fn new(response: impl Into<String>) -> Arc<Self> {
        Arc::new(Self { responses: Mutex::new(VecDeque::from([response.into()])) })
    }
}

impl Provider for ScriptedProvider {
    fn complete(&self, _request: Request) -> BoxStream<'static, ProviderEvent> {
        let response = self.responses.lock().unwrap().pop_front();
        let events = match response {
            Some(text) => {
                let content: Content = vec![Box::new(Text { text })];
                vec![ProviderEvent::Done {
                    content,
                    stop: StopReason::EndTurn,
                    usage: Usage::default(),
                }]
            }
            None => vec![ProviderEvent::Error("script exhausted".into())],
        };
        Box::pin(stream::iter(events))
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let built = DriverSession::builder(Harness::builder()).try_build()?;
    let session = built.into_harness()?;
    let handle = session
        .harness()
        .spawn(
            Agent::new(ScriptedProvider::new("offline response"), Arc::new(Chat)),
            harness_core::Seed::Prompt("offline smoke".into()),
        )
        .execute()
        .await?;
    let agent = handle.id;
    let wait = session.wait_for_finished(agent, Duration::from_secs(2)).await;
    let joined = handle.join().await?;
    let finished = matches!(wait, WaitOutcome::Satisfied(_));
    println!(
        "headless_smoke: agent={} finished={} reply={:?}",
        agent.as_u64(),
        finished,
        joined.text()
    );
    if !finished {
        anyhow::bail!("scripted agent did not finish")
    }
    let _ = session.shutdown().await;
    Ok(())
}
