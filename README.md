# harness

A Rust library for building LLM agents. `harness-core` is the runtime: it spawns agents, runs
their model and tool calls through middleware, journals every message so an agent can be resumed
after a crash, and routes messages between agents in one process. It holds no opinions. Providers,
control loops (policies), tools, middleware and journals are traits, and the reference crates
implement the ones most programs want.

## Quickstart

One agent with one typed tool, on any Anthropic-compatible API:

```rust
use std::sync::Arc;

use harness_anthropic::AnthropicBuilder;
use harness_core::{Agent, Cx, Harness, Tool, ToolError};
use harness_policies::Chat;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Add {
    a: i64,
    b: i64,
}

struct Adder;

impl Tool for Adder {
    type Input = Add;
    type Output = i64;
    fn name(&self) -> &str {
        "add"
    }
    fn description(&self) -> &str {
        "Add two integers."
    }
    async fn call(&self, input: Add, _cx: Cx) -> Result<i64, ToolError> {
        Ok(input.a + input.b)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = std::env::var("HARNESS_MODEL")?;
    let provider = AnthropicBuilder::from_env()?.default_model(model).default_max_tokens(1024);
    let agent = Agent::new(Arc::new(provider.build()?), Arc::new(Chat)).tool(Arc::new(Adder));

    let harness = Harness::builder().build();
    let mut handle = harness.spawn(agent).prompt("What is 1234 + 5678?").execute().await?;
    println!("{}", handle.join().await?.text());
    harness.shutdown().await;
    Ok(())
}
```

A tool is a type implementing `Tool`, whose input and output schemas are derived from its Rust
types. The program depends on `harness-core`, `harness-policies`, `harness-anthropic`, `tokio`
(features `macros` and `rt-multi-thread`), `anyhow`, `serde` and `schemars`.
`AnthropicBuilder::from_env` reads `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`) and
`ANTHROPIC_BASE_URL`. The [`typed-tool`](examples/typed-tool) example adds a tool that keeps
state and one that fails.

## Crates

| Crate | What it is |
|---|---|
| [`harness-core`](crates/harness-core) | The runtime, the traits, and the guarantees |
| [`harness-policies`](crates/harness-policies) | Control loops: `Chat`, `StructuredOutput`, `Service`, `Collaborative` |
| [`harness-middleware`](crates/harness-middleware) | `Budget`, `TurnLimit`, `Retry`, `Cache`, `Summarize`, `Rag`, `Approval`, schema and output validation |
| [`harness-tools`](crates/harness-tools) | `read_file`, `write_file`, `edit`, `bash`, and `TaskTool` for sub-agents |
| [`harness-codemode`](crates/harness-codemode) | `CodeTool`: the model writes JavaScript that calls other tools |
| [`harness-skills`](crates/harness-skills) | Named skills: descriptions in the system prompt, full instructions loaded on demand |
| [`harness-anthropic`](crates/harness-anthropic), [`harness-openai`](crates/harness-openai) | Providers for Anthropic- and OpenAI-compatible APIs |
| [`harness-journal-jsonl`](crates/harness-journal-jsonl), [`harness-journal-sqlite`](crates/harness-journal-sqlite) | Durable journals |
| [`harness-testing`](crates/harness-testing) | A scripted provider, an in-memory journal, and test helpers |

## Examples

Each reads its provider from the environment, as above, except `context-summary`, which runs
offline.

- [`typed-tool`](examples/typed-tool): two typed tools, one of them keeping state.
- [`structured-output`](examples/structured-output): a result that is a validated Rust value.
- [`service-chat`](examples/service-chat): a terminal chat with a long-lived agent.
- [`single-agent`](examples/single-agent), [`agent-cli`](examples/agent-cli),
  [`collaborative-review`](examples/collaborative-review),
  [`context-summary`](examples/context-summary), [`provider-smoke`](examples/provider-smoke).

Run one with `cargo run -p typed-tool`.

## Docs

- [`docs/spec.md`](docs/spec.md): what the library promises, and where a change belongs.
- [`docs/architecture.md`](docs/architecture.md): how the pieces fit, and what survives a crash.
- [`docs/context-checkpoints.md`](docs/context-checkpoints.md): compaction and rewinds.
- [`docs/journal-consumers.md`](docs/journal-consumers.md): reading the journal as it grows.
- [`docs/skills.md`](docs/skills.md): the skills catalog and `read_skill`.
