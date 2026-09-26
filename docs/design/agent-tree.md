# Agent tree across processes

Status: accepted. This implements the spec's Cancellation guarantee and its rule that core does not assume a single process, for the case where an agent's child runs in another runtime.

## Problem

Inside one runtime, every child agent gets a cancel token derived from its parent's token (a child token), so cancelling an agent also cancels its descendants. The tree has no representation outside that token graph, which causes four problems:

- **No remote children.** An agent in another runtime cannot be made a real child.
- **Cancellation doesn't cross runtimes.** Cancelling a parent does not reach children in other runtimes.
- **Depth is lost.** Depth resets, so `Budget::max_depth` stops applying.
- **Parentage is lost.** `AgentSpawned.parent` is recorded as `None`. The same thing happens on resume even in a single process: a resumed depth-5 agent comes back as a root at depth 1.

## Decision

Core provides mechanism. The cross-runtime protocol lives in a reference crate, `harness-tree`.

Prior art supports this split:

- **Akka Typed** keeps parent/child local and uses watch across nodes.
- **Temporal** makes the tree and cancel requests durable.
- **No system** guarantees cancellation across a partition.

Before this change, only three of the needed pieces were impossible to build outside core:

- spawning with a given lineage;
- spawning under a caller-owned cancel scope;
- journaling custom durable events in an agent's order.

A fourth piece became necessary: telling shutdown apart from cancel, durably and without races. Without it, redeploying a node would cancel all the work it had delegated. Everything else can be built on the public API.

## Core mechanism (`harness-core`)

1. **Lineage.**
   - `Lineage` is a serializable list of ancestor ids, nearest first. Depth is `ancestors.len() + 1`.
   - `AgentSpawned.lineage` replaces `AgentSpawned.parent`. A record without it fails to load instead of resuming as a root.
   - The API exposes `Cx::lineage()`, `Cx::child_lineage()` and `SpawnReq::lineage()`. `SpawnReq::parent()` and `depth()` are derived from the lineage.
   - Resume restores the lineage from the agent's first `AgentSpawned`.
2. **Placement on `Harness` spawns.**
   - `SpawnBuilder::under(scope)` makes the new agent's token a child of a caller-owned `CancelScope`.
   - `SpawnBuilder::child_of(lineage)` sets the lineage of a fresh spawn.
   - `child_of` without `under` is `InvalidSpawn`, because a child that nothing can cancel must be a deliberate choice.
   - `child_of` combined with `resume_from` is also `InvalidSpawn`, because a resumed agent takes its lineage from the journal.
   - A resume without `under` runs under the runtime root. That is accurate: nothing live links it to a parent.
3. **Adopting an id.**
   - `Harness::reserve(id)` reserves a mailbox under a chosen id. It fails with `DuplicateAgent` if the id is already routed.
   - A fresh (non-resume) spawn onto an adopted id fails with `InvalidSpawn` if the journal already holds records for that id. Reusing an id would otherwise splice two agents' histories together.
4. **Custom durable events.**
   - `Cx::record(event)` journals a durable event that belongs to the calling agent.
   - It rejects core event types, non-durable events and other agents' events.
   - Every write for an agent goes through one per-agent writer: spawn, message appends, `Cx::record` and finish. The journal order and the observer order therefore always match, even when tools record concurrently.
   - After `AgentFinished` is recorded, `Cx::record` fails with `Closed`.
   - Resume projection ignores events it does not understand.
5. **Cancel cause.**
   - `Cx::cancel_cause() -> Option<CancelCause>` is `Cancelled` when the agent, a token ancestor, or the `CancelScope` it runs under was explicitly cancelled, and `ShutDown` when only runtime shutdown cancelled it.
   - The explicit flag is set before the token fires, so a watcher that wakes late still gets the right answer.
   - An agent stopped by shutdown finishes with `Error::ShutDown`, so the journal distinguishes the two.
   - `AgentFinished.cancel_cause` records the cause for every agent whose token was cancelled, whatever its policy returned, and is `None` otherwise.

## Reference protocol (`harness-tree`)

- **One tree service per runtime.** Each runtime runs a `TreeNode`, a service agent with a stable id that is supplied by configuration. The protocol messages are serializable content blocks exchanged by request/reply between services. They never reach the inboxes of worker agents.
- **Linking (parent side, runtime A).**
  1. `tree.link_child(&cx)` pre-allocates a child id and records `ChildLinked { parent, child }` in A's service stream.
  2. It returns a serializable `ChildLink { child, lineage, parent_service }`.
  3. The link is recorded before any request leaves A, so a crash cannot lose it.
- **Spawning (child side, runtime B).**
  1. The user's code sends the link, together with its own payload, to B's service.
  2. B reserves the child id and spawns with `child_of(link.lineage).under(scope)`, where `scope` belongs to B's service.
  3. B records `ChildSpawned` and replies.
  4. A link is single-use: the reserve and journal checks in core reject a second spawn on the same id.
  5. A cancel that arrives before the spawn leaves a tombstone, and the spawn is then refused with `Cancelled`.
- **Cancelling.**
  1. A watcher on A waits on the parent's token.
  2. If the parent's cancel cause is `ShutDown`, it does nothing: shutdown is not a cancel.
  3. Otherwise it records `CancelRequested { parent, children }` in A's service stream.
  4. It then asks each child's service to cancel, and retries with backoff until the child's service acknowledges.
  5. B only accepts cancels from the service that owns the link. It cancels the scope it holds, and the child's local subtree follows.
  6. B forwards the cancel to that child's own remote children through B's watcher.
  7. A cancel that stays undelivered emits `CancelUndelivered`.
- **Detaching.** When a child finishes, B tells A. A records `ChildDetached`, and the watcher stops tracking that child. The watcher exits once no linked children remain. A parent that finishes normally leaves its children running, which matches local semantics, and a later cancel of an ancestor still reaches them.
- **Recovery.**
  - On restart, a service resumes its own agent and replays its stream.
  - Cancels that are pending but unacknowledged are sent again.
  - Links whose parent resumes are watched again through the tree's spawn middleware.
  - A parent whose `AgentFinished` says cancelled (not shut down) triggers fan-out to its linked children that are still live.

## Guarantees after this change

- **Local descendants.** Descendants whose token descends from an agent's token, including agents spawned `under` a scope it controls, are cancelled synchronously with that agent.
- **Remote descendants.** Descendants linked through `harness-tree` are cancelled once their runtime is reachable. A cancel whose fan-out has started is durable and is retried across restarts of either side.
- **Partitions.** Nothing is promised during a partition.
- **Shutdown and crashes** are not cancels.
