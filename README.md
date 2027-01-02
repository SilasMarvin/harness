# harness

A Rust library for building LLM agents. Its core crate, `harness-core`, spawns agents, runs their
model and tool calls through middleware, journals every message of each agent's history so the
agent can be resumed after a crash, and delivers content between agents in one process. Core holds
no opinions: providers, control loops (policies), tools, middleware and journals are traits, and
the reference crates implement the ones most programs want.

## Quickstart

One agent with one typed tool, on the Anthropic API or any Anthropic-compatible one.

1. Create a binary crate:

```sh
cargo new my-agent
cd my-agent
```

2. Add the dependencies to its `Cargo.toml`. The crates are not on crates.io yet, so they come
   from the repository:

```toml
[dependencies]
harness-core = { git = "https://github.com/SilasMarvin/harness" }
harness-policies = { git = "https://github.com/SilasMarvin/harness" }
harness-anthropic = { git = "https://github.com/SilasMarvin/harness" }
anyhow = "1"
schemars = "1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

3. Replace `src/main.rs` with:

```rust
use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::Context;
use harness_anthropic::AnthropicBuilder;
use harness_core::Agent;
use harness_core::Cx;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::Tool;
use harness_core::ToolError;
use harness_policies::CONTINUE_PROMPT;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Turns;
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
        input.a.checked_add(input.b).ok_or_else(|| ToolError::message("the sum overflows"))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = std::env::var("HARNESS_MODEL").context("set HARNESS_MODEL to a model id")?;
    let provider = AnthropicBuilder::from_env()?.model(model).max_tokens(16_000).build()?;
    let chat = Chat::new(Turns {
        on_max_tokens: OnMaxTokens::Continue {
            in_a_row: NonZeroU32::new(3).unwrap(),
            prompt: CONTINUE_PROMPT.into(),
        },
        max_turns: None,
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    });
    let agent = Agent::new(Arc::new(provider), Arc::new(chat)).tool(Arc::new(Adder));

    // NoopJournal keeps nothing; a JSONL, SQLite or PostgreSQL journal makes agents resumable.
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let handle = harness.spawn(agent).prompt("What is 1234 + 5678?").execute().await?;
    println!("{}", handle.join().await?.text());
    harness.shutdown().await;
    Ok(())
}
```

4. Set the model and a credential. `HARNESS_MODEL` is this program's own variable, not the
   library's. `AnthropicBuilder::from_env` reads `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`),
   and `ANTHROPIC_BASE_URL` for an endpoint other than Anthropic's:

```sh
export HARNESS_MODEL=<model id>
export ANTHROPIC_API_KEY=<key>
```

5. Run it with `cargo run`. It prints the model's answer to "What is 1234 + 5678?", which the
   model got from the `add` tool. A missing variable ends the program with an error naming it.

In a checkout of this repository, `cargo run -p quickstart` runs the same program from
[`examples/quickstart`](examples/quickstart/src/main.rs).

A tool is a type implementing `Tool`; its input and output schemas are derived from its Rust
types. `Turns` says how the `Chat` policy steps the model: a reply cut off at the output token
limit is continued with `CONTINUE_PROMPT` up to three times in a row, no limit is set on the
number of model calls, and at most 16 tool calls run at once. The
[`typed-tool`](examples/typed-tool) example adds a tool that keeps state and one that fails.

For an OpenAI-compatible API, depend on `harness-openai` and build the provider with
`harness_openai::OpenAIBuilder::from_env`, which reads `OPENAI_API_KEY` and `OPENAI_BASE_URL`.
`cargo run -p harness-openai --example smoke` checks a key and endpoint with one streamed reply.
For Gemini, `harness-gemini` has the same, with `harness_gemini::GeminiBuilder::from_env` reading
`GEMINI_API_KEY`. A conversation begun on one of the three can go on with another.

`Harness::subscribe` returns every event emitted after it, from every agent: streamed text, tool
calls and results, spawns and finishes. The [`agent-cli`](examples/agent-cli) example prints them
as they stream.

## Crates

| Crate | What it is |
|---|---|
| [`harness-core`](crates/harness-core) | A runtime for LLM agents, extended through traits for providers, policies, tools, middleware and journals. An `Executor` decides what runs its tasks and timers. |
| [`harness-kernel`](crates/harness-kernel) | One agent's history and ordering rules as a synchronous state machine without IO. Internal to harness-core. |
| [`harness-policies`](crates/harness-policies) | Reference policies for harness-core: the Chat, StructuredOutput, Service and Collaborative control loops. |
| [`harness-middleware`](crates/harness-middleware) | Reference middleware for harness-core: Budget, TurnLimit, TurnWarning, Retry, Summarize, LowerBlocks, ResolveMedia and SchemaValidation. |
| [`harness-tools`](crates/harness-tools) | Reference tools for harness-core: reading, writing and editing files, running bash, and delegating to sub-agents. |
| [`harness-codemode`](crates/harness-codemode) | A tool for harness-core that runs model-written JavaScript over other tools, in QuickJS on WebAssembly. |
| [`harness-skills`](crates/harness-skills) | Named skills for harness-core agents: descriptions in the system message, bodies loaded on demand. |
| [`harness-follow`](crates/harness-follow) | Follows one agent for a UI: its journal records in order, and the reply under way as it streams. |
| [`harness-anthropic`](crates/harness-anthropic) | A harness-core provider for the Anthropic Messages API and Anthropic-compatible APIs. |
| [`harness-openai`](crates/harness-openai) | A harness-core provider for the OpenAI Chat Completions API and compatible APIs. |
| [`harness-gemini`](crates/harness-gemini) | A harness-core provider for the Gemini Interactions API. |
| [`harness-provider-http`](crates/harness-provider-http) | The HTTP half of a harness-core provider: sends a request and reads the reply the server streams back. |
| [`harness-journal-jsonl`](crates/harness-journal-jsonl) | A durable harness-core journal in one JSONL file, held by one process at a time. |
| [`harness-journal-sqlite`](crates/harness-journal-sqlite) | A durable harness-core journal in SQLite that several processes can share and consumers can follow. |
| [`harness-journal-postgres`](crates/harness-journal-postgres) | A durable harness-core journal in PostgreSQL that processes on several machines can share. |
| [`harness-testing`](crates/harness-testing) | Test support for code built on harness-core: a scripted provider, an in-memory journal, test tools and subscription helpers. |
| [`harness-sim`](crates/harness-sim) | A deterministic simulator that runs harness-core agents under injected faults and checks what they leave behind. |

## Examples

[`examples/README.md`](examples/README.md) lists every example and showcase harness and the
environment variables they read. After the quickstart, in order:

- [`typed-tool`](examples/typed-tool): a tool that keeps state, and a budget.
- [`structured-output`](examples/structured-output): a result that is a validated Rust value.
- [`service-chat`](examples/service-chat): a long-lived agent, journaled and resumed.
- [`agent-cli`](examples/agent-cli): a coding agent with a sub-agent, printing every event.
- [`collaborative-review`](examples/collaborative-review): two peer agents sending to each other.
- [`acp-agent`](examples/acp-agent): a coding agent for an editor, over the Agent Client Protocol.

The [`showcase`](showcase) harnesses are larger agent architectures, each a few hundred to a thousand
lines with a terminal UI.

## Docs

- [`docs/spec.md`](docs/spec.md): what the library promises, and where a change belongs.
- [`docs/architecture.md`](docs/architecture.md): the vocabulary, how the pieces fit, and what a
  crash loses.
- [`docs/context-checkpoints.md`](docs/context-checkpoints.md): compaction and rewinds.
- [`docs/journal-consumers.md`](docs/journal-consumers.md): reading the journal as it grows.
- [`docs/decisions.md`](docs/decisions.md): changes considered and not made, and why.
- Each crate's guide is its crate documentation: `cargo doc --open -p <crate>`.

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option. Unless you state otherwise, any contribution you
submit for inclusion is dual-licensed as above, without additional terms or conditions.

`harness-tools` adapts code from pi-coding-agent and `harness-codemode` embeds QuickJS-NG and other
third-party code in `guest.wasm`; their notices are in each crate's `THIRD_PARTY_NOTICES`.
