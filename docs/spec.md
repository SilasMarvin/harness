# Harness Spec

Harness is a general-purpose Rust library for building LLM agents. It is for anyone: us and external users. It supplies the building blocks. Users decide how agents behave.

## Layers

| Layer | Crates | Contains |
|---|---|---|
| Core | `harness-core` | Mechanism: primitives, traits, runtime, guarantees. No opinions. |
| Reference | `harness-middleware`, `harness-policies`, `harness-tools`, `harness-skills`, `harness-anthropic`, `harness-openai`, `harness-journal-*` | Opinionated implementations of core traits that many users will want. Optional. |
| Test support | `harness-testing` | Scripted providers, in-memory journal, and helpers for testing code built on core. |
| Examples | `examples/*`, `showcase/*` | Consumers of the library. Nothing in core or reference depends on them. |

Core never holds or installs a concrete middleware, policy, tool, provider, journal, or limit. Core does name, in `Limit`, the limits it and the reference crates report, so a caller can match them; `Limit::Other` keeps the set open. A reference crate uses only core's public API; if it needs anything more, core is missing an extension point.

## Extension points

Users can supply their own implementation of every one of these without forking core:

- providers, tools, policies, middleware (spawn, model call, tool call, context preparation), journals
- content block types, and custom events (`CustomEvent` values, which travel as `Event::Custom`; the `Event` enum itself is core's)

Core assumes a single process: a runtime's agents all live in it and message each other in memory. Agent ids are unique and stable across restarts, and all content and events are serializable, so agents can be journaled and resumed.

## Guarantees

Core enforces these. Nothing else, core included, may weaken them.

- **Durability.** Every runtime is built with a journal (`NoopJournal` is the explicit choice of none). Every message appended to an agent's history is durably journaled before the agent takes its next step. A failed journal write fails the agent; it is never logged and ignored. Spawn, message, model-call completion, interrupt, and finish events are durable, as are custom durable events an agent records with `Cx::record`; each agent's durable events are journaled in that agent's order. Everything else (for example text deltas) is telemetry: best-effort and not journaled. Deliveries waiting in an inbox are not journaled either: an agent's inbox is lost when its process stops, and a resumed agent starts with an empty one.
- **Ordering.** Each agent's events have a total order, and the journal and every event subscription see them in that order. Sequence numbers increase monotonically within a journal. There is no ordering across agents.
- **Subscribers never block agents.** A subscription that falls behind drops events, telemetry before durable ones, and is told explicitly how many it missed.
- **Cancellation.** Every sub-agent is spawned with `Cx::spawn` and a `Lifetime`, which says what ends it:
  - `Lifetime::Call`: the call (a tool call, a model call, or a context update) whose `Cx` spawned it. When the call ends, the sub-agent is cancelled, and the call's result waits for it. An agent's own `Cx` belongs to no call, and spawning through it with `Call` is an error.
  - `Lifetime::Agent`: the agent that spawned it. When an agent finishes, its live sub-agents are cancelled, and it finishes only after they have.
  - `Lifetime::Detached`: the runtime. It keeps its lineage, but only its own cancel or shutdown stops it.

  A root agent is spawned from `Harness` and runs under the runtime; so does a resumed agent, whatever its lineage. Cancelling an agent synchronously cancels every descendant it spawned, directly or through its own sub-agents, except detached ones, so sub-agents that are not detached never outlive their parent. Because callers wait, a cancelled agent must stop promptly. Shutdown is not a cancel: an agent reports which of the three causes stopped it, and one stopped by shutdown finishes with `ShutDown` rather than `Cancelled`, in the journal and to its joiner. A sub-agent stopped because its parent finished reports `ParentFinished` and finishes with `Cancelled`. In-flight model streams and tool calls get the cancel signal. After a cancel, the history (in memory and in the journal) is still valid provider input: every tool use has a tool result. Interrupting an agent cancels the model call, context update, and tool calls of its work since it last waited for input in the same way, without cancelling the agent, and leaves the history just as valid. The session call that reports an interrupt journals it, with what the interrupt left in the history, before it returns. `sample` and the waits for input (`Session::recv`, `Cx::wait_for_delivery`) are the exception: they journal nothing, and the interrupt they report is journaled by the agent's next session call that appends, or when the agent finishes, either way only once every tool use in the history is answered. Until then a crash loses it, and so does finishing with tool uses unanswered.
- **Loud failure.** Anything unsupported is an error. A provider that cannot represent a block type returns an error; it never drops the block or changes it silently.

## Non-goals

- Sandboxing, permissions, and path confinement. Tools run with the caller's authority. Constraining them is the user's job; reference tools must document that they are unconfined.
- Prompt design, model choice, and UI.
- Agents in more than one process: delivering messages between processes, and agent trees or cancellation that span them.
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
