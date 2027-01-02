# Specification

A general-purpose Rust library for building LLM agents. It supplies the building blocks; users decide how agents behave. This page states what it promises and how to decide where a change belongs. [`architecture.md`](./architecture.md) defines the vocabulary, and each item's rustdoc states its exact behavior.

## Layers

| Layer | Crates | Contains |
|---|---|---|
| Core | `harness-core`, `harness-kernel` | Mechanism: primitives, traits, the runtime, guarantees. No opinions. `harness-kernel` decides, as a state machine without IO, everything about one agent that depends on order: its history rules, what runs when, and which stop or interrupt counts. Core drives it and decides none of that itself. The kernel is internal: only core may depend on it. |
| Reference | every other `harness-*` crate except the test support ones (the [README](../README.md#crates) lists them) | Opinionated implementations of core traits that many users will want, and `harness-provider-http`, which providers build on. Optional. `harness-codemode` embeds a WebAssembly guest built from `crates/harness-codemode/guest`, a workspace of its own. |
| Test support | `harness-testing`, `harness-sim` | `harness-testing`: a scripted provider, an in-memory journal, and helpers for testing code built on core. `harness-sim`: a simulator that runs generated agents on core and checks these guarantees. |
| Examples | `examples/*`, `showcase/*`, and the `examples/` of a crate (the provider smoke tests, the code mode composition) | Consumers of the library. No core or reference crate depends on them. |

Core never holds or installs a concrete middleware, policy, tool, provider, journal, or limit. It defines `NoopJournal` so that choosing no journal is explicit. Core does name, in `Limit`, the limits it and the reference crates report, so a caller can match them; `Limit::Other` keeps the set open. A reference crate uses only core's public API; if it needs anything more, core is missing an extension point.

## Extension points

Users can supply their own implementation of every one of these without forking core:

- providers, tools, policies, middleware (spawn, model call, tool call, context update), journals
- custom events (`CustomEvent` values, which travel as `Event::Custom`) and custom content blocks (`CustomBlock` values, which travel as `Block::Custom`)
- the executor (`Executor`), which runs every task the runtime starts and times its waits: Tokio unless `HarnessBuilder::executor` says otherwise

The `Event` and `Block` enums themselves are core's. `Block` is closed, so code that handles every block stops compiling when core adds one. A custom block is a tagged JSON object to everything but the code that defines it: it has no text form, as an image has none, and a provider that cannot represent it fails the request unless `LowerBlocks` or another model middleware rewrites it first.

Core assumes a single process: a runtime's agents all live in it and reach each other's inboxes in memory. Agent ids are unique and stable across restarts, and all content and events are serializable, so agents can be journaled and resumed. Every task and timer of core's goes through an `Executor`, which a program can replace.

## Guarantees

Core enforces these. Nothing else, core included, may weaken them.

- **Durability.** Every runtime is built with a journal (`NoopJournal` is the explicit choice of none). Every message appended to an agent's history is durably journaled before the agent takes its next step. A failed journal write fails the agent; it is never logged and ignored. The durable events, which `Event::is_durable` lists, are journaled in each agent's order. Everything else (for example text deltas) is telemetry: best-effort and not journaled. Deliveries waiting in an inbox are not journaled either: an agent's inbox is lost when its process stops, and a resumed agent starts with an empty one. A build refuses to resume, abandon or read the history of an agent whose records need a feature it lacks (`UnknownEvent`), rather than skip them. A resume is one append: the agent's start, the results its tools recovered, and its new input. One that read an agent before its newest record was journaled, or before it was removed, fails and journals nothing. One whose append fails for another reason may leave the agent open in the journal, and can be made again. Runtimes may share an open journal if no two of them run the same agent at once: nothing stops a second one on the same journal object from resuming an agent that is running but has journaled nothing since. Several runtimes share a SQLite file with a journal object each, and those refuse to start, resume or finish an agent that another one runs. Runtimes that share a PostgreSQL schema have a journal object each too; there the newest resume or abandon takes the agent, and the next append of the one that ran it fails. Either refusal is a `HeldElsewhere`, and not the `Journal` error of a storage that failed, so a program can tell an agent to leave alone from one to resume.
- **A valid history.** An agent's history is valid provider input at every model call, whatever a policy, a provider, a middleware or a caller supplies: a seed, message, reply, note or checkpoint that would break it is refused before anything is journaled. The rules are in `Session::push`. A session shows its policy the history as its last operation left it, and a checkpoint of a history that has changed since is refused.
- **Ordering.** Each agent's events have a total order, and the journal and every event subscription see them in that order. Sequence numbers increase monotonically within a journal. There is no ordering across agents. An agent's finish is the last event of its run that a subscription sees, telemetry included. A resume or abandon that fails is no run: all it publishes is a `DeliveryDropped` for each delivery sent to it.
- **Subscribers never block agents.** A subscription that falls behind drops events, telemetry before durable ones, and is told explicitly how many it missed.
- **Cancellation.** Every sub-agent is spawned with `Cx::spawn` and a `Lifetime`, which says what ends it:
  - `Lifetime::Call`: the call (a tool call, a model call, or a context update) whose `Cx` spawned it. When the call ends, the sub-agent is cancelled, and the call's result waits for it. An agent's own `Cx` belongs to no call, and spawning through it with `Call` is an error.
  - `Lifetime::Agent`: the agent that spawned it. When an agent finishes, its live sub-agents are cancelled, and it finishes only after they have.
  - `Lifetime::Detached`: the runtime. It keeps its lineage, but only its own cancel or shutdown stops it.

  A root agent is spawned from `Harness` and runs under the runtime; so does an agent resumed with `Harness::resume`, whatever its lineage. An agent resumes a sub-agent of its own with `Cx::resume` and a `Lifetime`, which then says what ends it as for one it spawns; an agent that is not its sub-agent is refused. Cancelling an agent synchronously cancels every descendant it spawned or resumed, directly or through its own sub-agents, except detached ones, so sub-agents that are not detached never outlive their parent. Because callers wait, a cancelled agent must stop promptly. An agent stopped this way records which cause stopped it: a cancel, its parent finishing, or shutdown. Shutdown is not a cancel: an agent stopped by shutdown finishes with `ShutDown` rather than `Cancelled`, in the journal and to its joiner. A sub-agent stopped because its parent finished reports `ParentFinished` and finishes with `Cancelled`. A shutdown waits for the agents that have started and the journal writes that were asked for, and for two futures a caller may hold: that of a `Cx::invoke_tool` it has polled, which runs the tool, so its agent finishes only once the future has or is dropped; and that of a session operation, if the policy awaits another behind it. A spawn or resume still under way then is refused and journals nothing. After a cancel or a shutdown, the history in memory and in the journal is valid provider input: every tool use has a tool result. The one exception an agent opts into with `Agent::keep_parked_calls`: a tool call that waits in `Cx::parked` when a shutdown or anything but a cancel or an interrupt ends the run stays unanswered, and a resumed agent runs it again from its start. So such a tool must not act before it parks.
- **Dropping a future.** Any future of core's may be dropped at any await. A journal write already asked for still completes and takes effect, before whatever the agent does next; everything else the future was doing stops, and tool uses it leaves unanswered are answered. A dropped spawn or resume whose write was asked for leaves an agent that runs as if it had not been dropped; before that, it leaves nothing.
- **Interrupts.** Interrupting an agent cancels its current work (the model call, context update, and tool calls it is running) as a cancel would, without ending the agent, and leaves the history equally valid. Every session call and wait that reports an interrupt, `sample` included, does so only once the interrupt is journaled. An interrupt reaches only the work it was made for: work ends when the agent waits for input, and when an interrupt of it is reported, and an interrupt made while it is still being reported does nothing. `AgentHandle::interrupt` defines the work an interrupt covers and how each session call reports it.
- **A call's own sub-agents.** `Cx::call_agent` gives a tool call the same sub-agent for the same key whenever a resumed agent runs the call again, and gives no two calls one. A sub-agent that has ended with a message or a failure is not run again. One that its journal failed has not ended, and the call is not answered with that: the agent that made the call fails as if its own write had, and so on up to the root, which a program then resumes. `AgentFinished::end` says which finished runs have work left.
- **Calls that must finish.** A tool can say that a call to it that has started must finish (`Tool::must_finish`), and then only a cancel or a shutdown stops the call. An interrupt, a dropped dispatch, a failed journal write, and the end of the policy or of what a sub-agent belongs to all wait for it, in the agent and in every sub-agent they stop. An interrupt is reported only once the result the call returned is journaled. `Harness::shutdown_with_grace` gives such calls time to finish, and `Harness::shutdown` gives none. While a call is parked it may be stopped as any other. This holds while the process lives: one that is killed stops a call anywhere, so a tool whose effect must never be left half done makes it atomic too.
- **User code fails alone.** Wakers, futures and the drops of users' values run with no lock of core's held, so they may call back into any agent. A panic in one fails at most the call or agent it belongs to: every other waits, stops and finishes as it would have. The tokens of `Cx::cancel_token` are tokio-util's, which wakes a token's waiters under a lock it shares with the other tokens of the same call; `Cx::cancel_token` says what a waker that runs its task on the spot must not do there. Whatever cancels such tokens waits for the wakers that another thread runs as it cancels the same ones, the one place where a call into core waits for user code on another thread. An error that says an agent was stopped or interrupted, a harness shut down, or a journal failed never passes for this agent's own: where a middleware chain returns another's, the call or spawn fails with `Failed`.
- **Loud failure.** Anything unsupported is an error. A provider that cannot represent a block type returns an error; it never drops the block or changes it silently. Reasoning is the exception: only the API that wrote it can read it, so a provider leaves out reasoning marked as another API's, and may say "Continue from here." as the user where its API needs that to go on without it. So a conversation can move between APIs.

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
