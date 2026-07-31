//! Offline offscreen-TUI smoke for the harness driver.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use frontend_tui::builtins::ConversationPanel;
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
use harness_driver::EventMode;
use harness_driver::StepOutcome;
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
    let built = DriverSession::builder(Harness::builder())
        .mode(EventMode::WithTui { width: 64, height: 12 })
        .try_build()?;
    let mut session = built.into_tui()?;
    let handle = session
        .harness()
        .spawn(
            Agent::new(ScriptedProvider::new("offline TUI response"), Arc::new(Chat)),
            harness_core::Seed::Prompt("offline TUI smoke".into()),
        )
        .execute()
        .await?;
    let agent = handle.id;
    session.open_panel(Box::new(ConversationPanel::new(agent)));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut wait = WaitOutcome::Timeout;
    while tokio::time::Instant::now() < deadline {
        let outcome = session.drain_until_quiescent().await?;
        wait = session.wait_for_finished(agent, Duration::ZERO).await;
        if matches!(&wait, WaitOutcome::Satisfied(_)) {
            break;
        }
        if matches!(outcome, StepOutcome::Quit) {
            anyhow::bail!("TUI quit before the scripted agent finished")
        }
        tokio::task::yield_now().await;
    }
    if !matches!(&wait, WaitOutcome::Satisfied(_)) {
        anyhow::bail!("scripted TUI agent did not finish")
    }

    let rendered = session.render();
    let joined = handle.join().await?;
    println!(
        "tui_smoke: agent={} finished=true rendered_lines={} reply={:?}",
        agent.as_u64(),
        rendered.lines().count(),
        joined.text()
    );
    let _ = session.shutdown().await;
    Ok(())
}
