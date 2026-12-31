# Examples

Programs built on the library, from one agent with one tool to multi-agent harnesses. None of them
is a dependency of a library crate.

## Environment

Every example that calls a model reads its settings from the environment. The library itself reads
none of these except through `AnthropicBuilder::from_env`, `OpenAIBuilder::from_env` and
`GeminiBuilder::from_env`, which the programs call.

| Variable | Read by | Meaning |
|---|---|---|
| `HARNESS_MODEL` | every program that calls a model | The model id. Required. |
| `HARNESS_FAST_MODEL` | `em`, `navigator`, `fan-out` and `core-war` | The model for their helper agents (scouts, engineers, troops, the navigator). Optional; `HARNESS_MODEL` when unset. |
| `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` | every program on the Anthropic provider | The credential, sent as `x-api-key` or as a bearer token. Set exactly one. |
| `ANTHROPIC_BASE_URL` | every program on the Anthropic provider | An Anthropic-compatible endpoint. Optional; Anthropic's API when unset. |
| `OPENAI_API_KEY`, `OPENAI_BASE_URL` | the `harness-openai` smoke example | The credential, required, and a Chat Completions-compatible endpoint, optional. |
| `GEMINI_API_KEY` | the `harness-gemini` smoke example and live tests | The credential. Required. |

A program started with a required variable unset exits with an error that names it.

## Learning order

Run one with `cargo run -p <name>`.

1. [`quickstart`](quickstart): one agent with one typed tool. The program the root README walks
   through.
2. [`typed-tool`](typed-tool): two typed tools, one keeping state across calls, under a token
   `Budget` and a `TurnLimit`.
3. [`structured-output`](structured-output): a result that is a validated Rust value, with
   `StructuredOutput`.
4. [`service-chat`](service-chat): a terminal chat with a long-lived `Service` agent, journaled to
   a file and resumed from it on the next run, with `Summarize` compacting its history and a token
   `Budget` that counts what earlier runs spent. It takes the journal's path:
   `cargo run -p service-chat -- chat.jsonl`.
5. [`agent-cli`](agent-cli): a coding agent with the file and shell tools and a `TaskTool`
   sub-agent, printing every event as it streams. It takes the prompt:
   `cargo run -p agent-cli -- "summarize what this repository does"`.
6. [`collaborative-review`](collaborative-review): a parent agent's `review` tool starts two
   named peers that discuss the task under `Collaborative`, sending to each other through reserved
   inboxes, until each calls `finish_review`. It takes the prompt:
   `cargo run -p collaborative-review -- "review the error types in crates/harness-core"`.
7. [`acp-agent`](acp-agent): a coding agent that an editor drives over the
   [Agent Client Protocol](https://agentclientprotocol.com), each session a `Service` agent. The
   user allows or rejects its tool calls and can cancel a turn, and a session loaded again replays
   its conversation and goes on with what was under way. The editor starts it with the path of its
   SQLite journal: `acp-agent sessions.db`.

Three more live beside the crates they exercise:

- `cargo run -p harness-codemode --example composition` runs a code tool over two typed tools on a
  scripted provider. It needs no credential.
- `cargo run -p harness-anthropic --example smoke`, and the same of `harness-openai` and
  `harness-gemini`, stream one reply from a provider, to check a credential and endpoint.

## Showcase

The [`showcase`](../showcase) directory holds agent architectures built from the library in a few
hundred to a thousand lines each, with a plain terminal UI from [`showcase-term`](../showcase/term). The coding
ones work on [`ledger`](../showcase/ledger), a small Python project, and each README shows a real
run. The runs shown used Xiaomi MiMo v2.6 (pro and flash) through an Anthropic-compatible endpoint.

- [`em`](../showcase/em): you plan with an engineering manager. Its read-only scouts explore the
  code, its engineers build each approved step, and it sends back work the plan did not ask for.
- [`plan-guard`](../showcase/plan-guard): every write a coding agent makes is checked against the
  plan by a judge model; a refused write needs an amendment you approve.
- [`navigator`](../showcase/navigator): a second agent reviews each edit the driver makes and
  tells it when one needs changing, reopening the driver if it had already finished.
- [`fan-out`](../showcase/fan-out): a lead agent sends every request to N sub-agents at once and
  answers from their replies: read-only engineers answering a question, or engineers coding in
  separate worktrees, with the pick of the best two landing.
- [`core-war`](../showcase/core-war): two teams of agents fight over one runtime with spawn,
  cancel and interrupt.

Each one's tests run offline on a scripted provider: `cargo test -p <name>`.
