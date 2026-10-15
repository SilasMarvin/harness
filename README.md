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
schemars = "1"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## Watching agents

`Harness::subscribe` returns an `Events` that receives every event emitted after it, from every
agent: streamed text, tool calls and results, spawns and finishes. The
[`agent-cli`](examples/agent-cli/src/printer.rs) example prints them as they stream, and
[Architecture](docs/architecture.md) says which are durable and what a retry does to streamed text.

## Crates

| Crate | What it is |
|---|---|
| [`harness-core`](crates/harness-core) | The runtime, the traits, and the guarantees |
| [`harness-policies`](crates/harness-policies) | Control loops: `Chat`, `StructuredOutput`, `Service`, `Collaborative` |
| [`harness-middleware`](crates/harness-middleware) | `Budget`, `TurnLimit`, `Retry`, `Summarize`, `LowerBlocks`, `SchemaValidation` |
| [`harness-tools`](crates/harness-tools) | `read_file`, `write_file`, `edit`, `bash`, and `TaskTool` for sub-agents |
| [`harness-codemode`](crates/harness-codemode) | `CodeTool`: the model writes JavaScript that calls other tools |
| [`harness-skills`](crates/harness-skills) | Named skills: descriptions in the system prompt, full instructions loaded on demand |
| [`harness-anthropic`](crates/harness-anthropic), [`harness-openai`](crates/harness-openai) | Providers for Anthropic- and OpenAI-compatible APIs |
| [`harness-journal-jsonl`](crates/harness-journal-jsonl), [`harness-journal-sqlite`](crates/harness-journal-sqlite) | Durable journals |
| [`harness-testing`](crates/harness-testing) | A scripted provider, an in-memory journal, and test helpers |

## Examples

In learning order; each reads its provider from the environment, as above. For a first run with no
API key, `cargo test -p harness-core --doc` runs the crate's example: an agent with a custom policy
on a scripted provider.

- [`typed-tool`](examples/typed-tool): two typed tools, one of them keeping state, under a token
  budget and a turn limit.
- [`structured-output`](examples/structured-output): a result that is a validated Rust value.
- [`service-chat`](examples/service-chat): a terminal chat with a long-lived agent, journaled to
  a file and resumed from it on the next run, with `Summarize` compacting its history and a token
  `Budget` that counts what earlier runs spent.
- [`agent-cli`](examples/agent-cli): a coding agent with the file and shell tools and a
  `TaskTool` sub-agent, printing every event.
- [`collaborative-review`](examples/collaborative-review): several agents. A parent's `review`
  tool starts two named peers that discuss the task under `Collaborative`, messaging each other
  through reserved mailboxes, until each calls `finish_review`.

Run one with `cargo run -p <name>`, as in `cargo run -p typed-tool`. service-chat also takes its
journal's path: `cargo run -p service-chat -- chat.jsonl`.

### Showcase harnesses

Agent architectures built from the library in a few hundred lines each, with a plain terminal
UI. The coding ones work on [`showcase-fixture`](examples/showcase-fixture/ledger), a small
Python project; each README shows a real run.

- [`em`](examples/em): you plan with an engineering manager. Its read-only scouts explore the
  code, its engineers build each approved step, and it sends back work the plan did not ask for.
- [`plan-guard`](examples/plan-guard): every write a coding agent makes is checked against the
  plan by a judge model; a refused write needs an amendment you approve.
- [`navigator`](examples/navigator): a second agent reviews each edit the driver makes and
  messages it when one needs changing, reopening the driver if it had already finished.
- [`fan-out`](examples/fan-out): a lead agent sends every message to N sub-agents at once and
  answers from their replies: read-only engineers answering a question, or engineers coding in
  separate worktrees with the pick of the best two landing.
- [`core-war`](examples/core-war): two teams of agents fight over one runtime with spawn, cancel
  and interrupt.

## Docs

- [`docs/spec.md`](docs/spec.md): what the library promises, and where a change belongs.
- [`docs/architecture.md`](docs/architecture.md): how the pieces fit, and what survives a crash.
- [`docs/context-checkpoints.md`](docs/context-checkpoints.md): compaction and rewinds.
- [`docs/journal-consumers.md`](docs/journal-consumers.md): reading the journal as it grows.
- [`docs/skills.md`](docs/skills.md): the skills catalog and `read_skill`.

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option. Unless you state otherwise, any contribution you
submit for inclusion is dual-licensed as above, without additional terms or conditions.

`harness-tools` adapts code from pi-coding-agent and `harness-codemode` embeds QuickJS-NG and other
third-party code in `guest.wasm`; their notices are in each crate's `THIRD_PARTY_NOTICES`.
