//! End-to-end smoke test: stream one completion from the Anthropic API and print the streamed and
//! final text. `cargo run -p harness-anthropic --example smoke`.
//!
//! Environment:
//! - `HARNESS_MODEL` (required): model id
//! - `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (one required), and `ANTHROPIC_BASE_URL`
//!   (optional)

use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use futures::StreamExt;
use harness_anthropic::AnthropicBuilder;
use harness_core::Delta;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Text;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let provider = provider_from_env()?;

    let req = ModelRequest {
        messages: vec![Arc::new(Message::user(
            "Reply with exactly one short sentence saying hello.",
        ))],
        tools: vec![],
        params: ModelParams::new(),
    };

    let mut stream = provider.complete(req);
    let mut text = String::new();
    let mut done = None;
    while let Some(ev) = stream.next().await {
        match ev {
            ProviderEvent::Delta(Delta::Text(t)) => text.push_str(&t),
            ProviderEvent::Delta(Delta::Thinking(_) | Delta::ToolInput { .. }) => {}
            ProviderEvent::Done { content, stop, usage } => done = Some((content, stop, usage)),
            ProviderEvent::Error(e) => anyhow::bail!("provider error: {e}"),
        }
    }
    let (content, stop, usage) = done.context("no Done event")?;
    let final_text = content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<Text>())
        .map(|t| t.text.clone())
        .collect::<String>();
    println!("[{stop:?}] in={} out={}", usage.input_tokens, usage.output_tokens);
    println!("streamed: {text}");
    println!("final:    {final_text}");
    Ok(())
}

fn provider_from_env() -> Result<Arc<dyn Provider>> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    Ok(Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?))
}
