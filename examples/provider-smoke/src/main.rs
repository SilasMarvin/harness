//! End-to-end smoke test for whichever provider is selected at compile time.
//!
//! Reads `OPENAI_API_KEY` (preferred) or `MINIMAX_API_KEY`/`ANTHROPIC_API_KEY`
//! from the environment. Toggle the `provider` feature in `Cargo.toml` to switch
//! between Anthropic and OpenAI.

#[cfg(feature = "anthropic")]
mod inner {
    use std::sync::Arc;

    use anyhow::Context;
    use anyhow::Result;
    use futures::StreamExt;
    use harness_core::Message;
    use harness_core::content::Text;
    use harness_core::provider::Provider;
    use provider_anthropic::Anthropic;
    use provider_anthropic::AuthHeader;

    pub async fn run() -> Result<()> {
        let api_key = std::env::var("MINIMAX_API_KEY")
            .or_else(|_| std::env::var("ANTHROPIC_API_KEY"))
            .context("set MINIMAX_API_KEY or ANTHROPIC_API_KEY")?;

        let provider = Anthropic::builder()
            .api_key(api_key)
            .base_url("https://api.minimax.io/anthropic")
            .default_model("MiniMax-M3")
            .default_max_tokens(2048)
            .auth_header(AuthHeader::Bearer)
            .build();

        let req = harness_core::provider::Request {
            messages: vec![Arc::new(Message::user(
                "Reply with exactly one short sentence saying hello.",
            ))],
            tools: vec![],
            params: harness_core::ModelParams::default(),
        };

        let mut stream = provider.complete(req);
        let mut text = String::new();
        let mut done = None;
        while let Some(ev) = stream.next().await {
            match ev {
                harness_core::ProviderEvent::Delta(harness_core::Delta::Text(t)) => {
                    text.push_str(&t)
                }
                harness_core::ProviderEvent::Delta(
                    harness_core::Delta::ToolUseStart { .. }
                    | harness_core::Delta::ToolUseArgs { .. }
                    | harness_core::Delta::Reasoning(_),
                ) => {}
                harness_core::ProviderEvent::Done { content, stop, usage } => {
                    done = Some((content, stop, usage));
                }
                harness_core::ProviderEvent::Error(e) => anyhow::bail!("provider error: {e}"),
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
}

#[cfg(feature = "openai")]
mod inner {
    use std::sync::Arc;

    use anyhow::Context;
    use anyhow::Result;
    use futures::StreamExt;
    use harness_core::Message;
    use harness_core::content::Text;
    use harness_core::provider::Provider;
    use provider_openai::OpenAI;

    pub async fn run() -> Result<()> {
        let api_key = std::env::var("OPENAI_API_KEY").context("set OPENAI_API_KEY")?;

        let provider = OpenAI::builder().api_key(api_key).default_model("gpt-4o-mini").build();

        let req = harness_core::provider::Request {
            messages: vec![Arc::new(Message::user(
                "Reply with exactly one short sentence saying hello.",
            ))],
            tools: vec![],
            params: harness_core::ModelParams::default(),
        };

        let mut stream = provider.complete(req);
        let mut text = String::new();
        let mut done = None;
        while let Some(ev) = stream.next().await {
            match ev {
                harness_core::ProviderEvent::Delta(harness_core::Delta::Text(t)) => {
                    text.push_str(&t)
                }
                harness_core::ProviderEvent::Delta(
                    harness_core::Delta::ToolUseStart { .. }
                    | harness_core::Delta::ToolUseArgs { .. }
                    | harness_core::Delta::Reasoning(_),
                ) => {}
                harness_core::ProviderEvent::Done { content, stop, usage } => {
                    done = Some((content, stop, usage));
                }
                harness_core::ProviderEvent::Error(e) => anyhow::bail!("provider error: {e}"),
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
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    inner::run().await
}
