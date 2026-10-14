# harness

A Rust library for building LLM agents. `harness-core` is the runtime: it spawns agents, runs
their model and tool calls through middleware, journals every message so an agent can be resumed
after a crash, and routes messages between agents in one process. It holds no opinions. Providers,
control loops (policies), tools, middleware and journals are traits, and the reference crates
implement the ones most programs want.

## Quickstart

One agent with one typed tool, on any Anthropic-compatible API:

```rust
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use harness_anthropic::AnthropicBuilder;
use harness_core::{Agent, Cx, Harness, NoopJournal, Tool, ToolError};
use harness_policies::{CONTINUE_PROMPT, Chat, OnMaxTokens, Turns};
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
    let provider = AnthropicBuilder::from_env()?.model(model).max_tokens(16_000);
    let chat = Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    });
    let agent = Agent::new(Arc::new(provider.build()?), Arc::new(chat)).tool(Arc::new(Adder));

    // NoopJournal keeps nothing; a JSONL or SQLite journal makes agents resumable.
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut handle = harness.spawn(agent).prompt("What is 1234 + 5678?").execute().await?;
    println!("{}", handle.join().await?.text());
    harness.shutdown().await;
    Ok(())
}
```

A tool is a type implementing `Tool`, whose input and output schemas are derived from its Rust
types. `Turns` says how the policy steps the model: a reply cut off at the output token limit is
continued with `CONTINUE_PROMPT` up to three times in a row, nothing caps the model calls, and at
most 16 tool calls run at once. `HARNESS_MODEL` names the model, and `AnthropicBuilder::from_env` reads
`ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`) and `ANTHROPIC_BASE_URL`. The
[`typed-tool`](examples/typed-tool) example adds a tool that keeps state and one that fails.

The crates are not on crates.io; depend on them from the repository (or by `path` in a checkout):

```toml
[dependencies]
harness-core = { git = "https://github.com/SilasMarvin/harness" }
harness-policies = { git = "https://github.com/SilasMarvin/harness" }
harness-anthropic = { git = "https://github.com/SilasMarvin/harness" }
anyhow = "1"
async-trait = "0.1"
schemars = "1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## Watching agents

`Harness::subscribe` returns an `Events` that receives every event emitted after it, from every
agent. Each is an `Arc<Event>`, an enum to `match`, as in
`if let Event::TextDelta(delta) = &*event`. To show one agent's reply as it streams, keep the
`TextDelta`s whose `agent` is that agent's id; `ThinkingDelta` and `ToolInputDelta` stream its
reasoning and its tool calls' input the same way. A later `ModelAttemptStarted` for the same `call`
means the call is being retried, and the deltas streamed before it are void. Deltas are the raw
stream: a subscriber that falls behind may miss some (it receives a `Lagged` saying how many), and
middleware may rewrite the reply after it streamed. The reply's `MessageAppended` is the final
text; replace the streamed text with it.
[Architecture](docs/architecture.md) has the rest of the event model.

## Crates

| Crate | What it is |
|---|---|
| [`harness-core`](crates/harness-core) | The runtime, the traits, and the guarantees |
| [`harness-policies`](crates/harness-policies) | Control loops: `Chat`, `StructuredOutput`, `Service`, `Collaborative` |
| [`harness-middleware`](crates/harness-middleware) | `Budget`, `TurnLimit`, `Retry`, `Cache`, `Summarize`, `Rag`, `LowerBlocks`, `Approval`, `SchemaValidation` |
| [`harness-tools`](crates/harness-tools) | `read_file`, `write_file`, `edit`, `bash`, and `TaskTool` for sub-agents |
| [`harness-codemode`](crates/harness-codemode) | `CodeTool`: the model writes JavaScript that calls other tools |
| [`harness-skills`](crates/harness-skills) | Named skills: descriptions in the system prompt, full instructions loaded on demand |
| [`harness-anthropic`](crates/harness-anthropic), [`harness-openai`](crates/harness-openai) | Providers for Anthropic- and OpenAI-compatible APIs |
| [`harness-journal-jsonl`](crates/harness-journal-jsonl), [`harness-journal-sqlite`](crates/harness-journal-sqlite) | Durable journals |
| [`harness-testing`](crates/harness-testing) | A scripted provider, an in-memory journal, and test helpers |

## Examples

Each reads its provider from the environment, as above, except `context-summary`, which runs
offline.

- [`single-agent`](examples/single-agent): one prompt, one answer, with a token budget and a turn
  limit.
- [`typed-tool`](examples/typed-tool): two typed tools, one of them keeping state.
- [`structured-output`](examples/structured-output): a result that is a validated Rust value.
- [`service-chat`](examples/service-chat): a terminal chat with a long-lived agent.
- [`agent-cli`](examples/agent-cli): a coding agent with the file and shell tools and a
  `TaskTool` sub-agent, printing every event.
- [`collaborative-review`](examples/collaborative-review): several agents. A parent's `review`
  tool starts two named peers that discuss the task under `Collaborative`, messaging each other
  through reserved mailboxes, until each calls `finish_review`.
- [`context-summary`](examples/context-summary): `Summarize` compacting a history, with scripted
  providers.
- [`provider-smoke`](examples/provider-smoke): one streamed request through the Anthropic or
  OpenAI provider.

Run one with `cargo run -p <name>`, as in `cargo run -p typed-tool`.

## Docs

- [`docs/spec.md`](docs/spec.md): what the library promises, and where a change belongs.
- [`docs/architecture.md`](docs/architecture.md): how the pieces fit, and what survives a crash.
- [`docs/context-checkpoints.md`](docs/context-checkpoints.md): compaction and rewinds.
- [`docs/journal-consumers.md`](docs/journal-consumers.md): reading the journal as it grows.
- [`docs/skills.md`](docs/skills.md): the skills catalog and `read_skill`.
