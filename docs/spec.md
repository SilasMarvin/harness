# Specification

A general-purpose Rust library for building LLM agents. It supplies the building blocks; users decide how agents behave. This page states what it promises and how to decide where a change belongs. [`architecture.md`](./architecture.md) defines the vocabulary, and each item's rustdoc states its exact behavior.

## Layers

| Layer | Crates | Contains |
|---|---|---|
| Core | `harness-core`, `harness-kernel` | Mechanism: primitives, traits, the runtime, guarantees. No opinions. `harness-kernel` holds the history and ordering rules of one agent as a state machine without IO. It is internal: only core may depend on it. |
| Reference | every other `harness-*` crate except `harness-testing` and `harness-sim` (the [README](../README.md#crates) lists them) | Opinionated implementations of core traits that many users will want, and `harness-provider-http`, which providers build on. Optional. `harness-codemode` embeds a WebAssembly guest built from `crates/harness-codemode/guest`, a workspace of its own. |
| Test support | `harness-testing`, `harness-sim` | `harness-testing` has a scripted provider, an in-memory journal, and helpers for testing code built on core. `harness-sim` runs core on an `Executor` of its own, with faults, and checks the guarantees below. |
| Examples | `examples/*`, `showcase/*`, and the `examples/` of a crate (the provider smoke tests, the code mode composition) | Consumers of the library. No core or reference crate depends on them. |

Core never holds or installs a concrete middleware, policy, tool, provider, journal, or limit. It defines `NoopJournal` so that choosing no journal is explicit. Core does name, in `Limit`, the limits it and the reference crates report, so a caller can match them; `Limit::Other` keeps the set open. A reference crate uses only core's public API; if it needs anything more, core is missing an extension point.

## Extension points

Users can supply their own implementation of every one of these without forking core:

- providers, tools, policies, middleware (spawn, model call, tool call, context update), journals
- custom events (`CustomEvent` values, which travel as `Event::Custom`) and custom content blocks (`CustomBlock` values, which travel as `Block::Custom`)
- the executor (`Executor`), which runs every task the runtime starts and times its waits: Tokio unless `HarnessBuilder::executor` says otherwise

The `Event` and `Block` enums themselves are core's. `Block` is closed, so code that handles every block stops compiling when core adds one. A custom block is a tagged JSON object to everything but the code that defines it: it has no text form, as an image has none, and a provider that cannot represent it fails the request unless `LowerBlocks` or another model middleware rewrites it first.

Core assumes a single process: a runtime's agents all live in it and reach each other's inboxes in memory. Agent ids are unique and stable across restarts, and all content and events are serializable, so agents can be journaled and resumed.

## Guarantees

Core enforces these. Nothing else, core included, may weaken them.

- **Durability.** Every runtime is built with a journal (`NoopJournal` is the explicit choice of none). Every message appended to an agent's history is durably journaled before the agent takes its next step. A failed journal write fails the agent; it is never logged and ignored. The durable events, which `Event::is_durable` lists, are journaled in each agent's order. Everything else (for example text deltas) is telemetry: best-effort and not journaled. Deliveries waiting in an inbox are not journaled either: an agent's inbox is lost when its process stops, and a resumed agent starts with an empty one. A resume that read an agent before its newest record was journaled, or before it was removed, fails and journals nothing.
- **Ordering.** Each agent's events have a total order, and the journal and every event subscription see them in that order. Sequence numbers increase monotonically within a journal. There is no ordering across agents.
- **Subscribers never block agents.** A subscription that falls behind drops events, telemetry before durable ones, and is told explicitly how many it missed.
- **Cancellation.** Every sub-agent is spawned with `Cx::spawn` and a `Lifetime`, which says what ends it:
  - `Lifetime::Call`: the call (a tool call, a model call, or a context update) whose `Cx` spawned it. When the call ends, the sub-agent is cancelled, and the call's result waits for it. An agent's own `Cx` belongs to no call, and spawning through it with `Call` is an error.
  - `Lifetime::Agent`: the agent that spawned it. When an agent finishes, its live sub-agents are cancelled, and it finishes only after they have.
  - `Lifetime::Detached`: the runtime. It keeps its lineage, but only its own cancel or shutdown stops it.

  A root agent is spawned from `Harness` and runs under the runtime; so does a resumed agent, whatever its lineage. Cancelling an agent synchronously cancels every descendant it spawned, directly or through its own sub-agents, except detached ones, so sub-agents that are not detached never outlive their parent. Because callers wait, a cancelled agent must stop promptly. An agent stopped this way records which cause stopped it: a cancel, its parent finishing, or shutdown. Shutdown is not a cancel: an agent stopped by shutdown finishes with `ShutDown` rather than `Cancelled`, in the journal and to its joiner. A sub-agent stopped because its parent finished reports `ParentFinished` and finishes with `Cancelled`. After a cancel or a shutdown, the history in memory and in the journal is valid provider input: every tool use has a tool result.
- **Interrupts.** Interrupting an agent cancels its current work (the model call, context update, and tool calls it is running) as a cancel would, without ending the agent, and leaves the history equally valid. An interrupt that a session call reports is journaled before that call returns, except one reported by `sample` or a wait for input, which is journaled later and lost if the process stops first. `AgentHandle::interrupt` defines the work an interrupt covers, how each session call reports it, and when a deferred one is journaled.
- **Loud failure.** Anything unsupported is an error. A provider that cannot represent a block type returns an error; it never drops the block or changes it silently.

## Non-goals

- Sandboxing, permissions, and path confinement. Tools run with the caller's authority. Constraining them is the user's job; reference tools must document that they are unconfined.
- Prompt design, model choice, and UI.
- Agents in more than one process: deliveries between processes, and agent trees or cancellation that span them.
- A stable API before 1.0. Break it whenever that serves this spec.

## Deciding where something goes

Work through these in order:

1. **Could a reasonable user want a different behavior?** Then it is not core. Put it in a reference crate. If needed, core adds a trait or hook it plugs into.
2. **Is there a feature users need to build themselves?** Core provides the mechanism (the data, the hook, the atomic primitive), not the feature. Example: core exposes an atomic live-agent reservation; `harness_middleware::Budget` enforces the limits.
3. **Does it weaken a guarantee?** Not allowed. If existing code violates a guarantee, fix that first.
4. **Does a user need to fork core to do it?** Then core is missing an extension point. Add one.
5. **Would it fail silently?** Make it an error.

## Design principles

- Optimize for the ideal future design, not existing patterns. Pay down design debt when you find it instead of encoding it into interfaces.
- Keep APIs explicit and consistent: one name and one path per concept, and the same conventions across core and reference crates.
