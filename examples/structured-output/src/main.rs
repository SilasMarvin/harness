//! An agent whose result is a JSON value of a Rust type. `StructuredOutput` sends the type's JSON
//! Schema with every request, and answers a reply that does not parse, or that `check` rejects,
//! with the reason, until the model gets it right or runs out of attempts.
//!
//! Environment:
//! - `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (one required): sent as `x-api-key` or as a
//!   bearer token
//! - `ANTHROPIC_BASE_URL` (optional): Anthropic-compatible endpoint
//! - `HARNESS_MODEL` (required): model id

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::OnMaxTokens;
use harness_policies::StructuredOutput;
use harness_policies::Turns;
use schemars::JsonSchema;
use serde::Deserialize;

// The schema the model is shown includes each field's `///` comment.
#[derive(Deserialize, JsonSchema)]
struct Itinerary {
    /// The city visited.
    city: String,
    /// One entry per day, in order.
    days: Vec<Day>,
}

#[derive(Deserialize, JsonSchema)]
struct Day {
    /// What to do before lunch.
    morning: String,
    /// What to do after lunch.
    afternoon: String,
}

const DAYS: usize = 3;

#[tokio::main]
async fn main() -> Result<()> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider = Arc::new(AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?);
    let city = std::env::args().nth(1).unwrap_or_else(|| "Lisbon".to_string());

    let turns = Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    };
    let policy = StructuredOutput::<Itinerary>::new(turns, NonZeroU32::new(3).unwrap()).check(
        |itinerary, _| match itinerary.days.len() {
            DAYS => Ok(()),
            n => Err(format!("the itinerary has {n} days; it must have exactly {DAYS}")),
        },
    );
    let agent = Agent::new(provider, Arc::new(policy));

    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let prompt = format!("Plan {DAYS} days in {city}.");
    let mut handle = harness.spawn(agent).prompt(prompt).execute().await?;
    let reply = handle.join().await?;
    harness.shutdown().await;

    let itinerary = StructuredOutput::<Itinerary>::parse(&reply.text())?;
    println!("{}", itinerary.city);
    for (i, day) in itinerary.days.iter().enumerate() {
        println!("day {}: {} / {}", i + 1, day.morning, day.afternoon);
    }
    Ok(())
}
