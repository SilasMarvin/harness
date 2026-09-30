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
6. **Wrapping a policy.** `Agent::map_policy(f)` replaces an agent's policy with `f` applied to it, so spawn middleware can change how an agent runs.
7. **Unreachable agents.** `Error::Unreachable(id)` is what a router returns when it cannot reach the process holding `id`. Unlike `UnknownAgent` and `Closed`, it does not mean the agent is gone.

## Reference protocol (`harness-tree`)

- **One tree service per runtime.** Each runtime runs a `TreeNode`, a service agent with a stable id that is supplied by configuration. The protocol messages are serializable content blocks exchanged by request/reply between services. They never reach the inboxes of worker agents.
- **Service failure.** A service whose journal write fails stops, as core fails an agent whose write fails. Later calls return the failure. It sends no reply to the request it was handling, so the requester retries; `Rejected` is only for requests that are unauthorized or malformed.
- **Linking (parent side, runtime A).**
  1. `tree.link_child(&cx, child_service)` pre-allocates a child id and records `ChildLinked { parent, child, child_service }` in A's service stream.
  2. It returns a serializable `ChildLink { child, lineage, parent_service, child_service }`. The link names B's service so that a cancel issued before the spawn request arrives still has somewhere to go.
  3. The link is recorded before any request leaves A, so a crash cannot lose it.
- **Spawning (child side, runtime B).**
  1. The user's code sends the link, together with its own payload, to B's service.
  2. B records `ChildSpawned` before it spawns, and `ChildNotSpawned` if the spawn fails. On restart, a `ChildSpawned` whose child has no `AgentSpawned` is treated as never run.
  3. B reserves the child id, spawns with `child_of(link.lineage).under(scope)`, where `scope` belongs to B's service, and replies.
  4. A link is single-use: the reserve and journal checks in core reject a second spawn on the same id.
  5. A cancel that arrives before the spawn leaves a tombstone for its sender. The spawn is then refused with `Cancelled` if the sender owns the link; a tombstone left by another service does not refuse it.
- **Cancelling.**
  1. A watcher on A waits on the parent's token.
  2. If the parent's cancel cause is `ShutDown`, it does nothing: shutdown is not a cancel.
  3. Otherwise it records `CancelRequested { parent, children }` in A's service stream.
  4. It then asks each child's service to cancel, and retries with backoff until the child's service acknowledges. A request with no answer in time fails with `Unreachable`.
  5. B only accepts cancels from the service that owns the link. It cancels the scope it holds, and the child's local subtree follows.
  6. B forwards the cancel to that child's own remote children: through B's watcher if the child is running, and directly if it has finished or is not running since B restarted.
  7. A cancel that stays undelivered emits `CancelUndelivered`.
- **Detaching.** When a child finishes, B tells A. A records `ChildDetached`, and the watcher stops tracking that child. The watcher exits once no linked children remain. A parent that finishes normally leaves its children running, which matches local semantics, and a later cancel of an ancestor still reaches them.
  - If the finished child still has open links of its own, B says so. A records `ChildReturned` instead, wakes waiters with the outcome, and keeps the link, so a later cancel still reaches the child's descendants. B reports again when the last of those links closes, and A then records `ChildDetached`.
- **Recovery.**
  - On restart, a service resumes its own agent and replays its stream. It answers no request until recovery has finished; requests that arrive meanwhile wait in its inbox.
  - Cancels that are pending but unacknowledged are sent again.
  - Links whose parent resumes are watched again through the tree's spawn middleware, `TreeLayer`. It is created before the runtime and installed with `layer_spawn`, then bound by `TreeNode::start`. Start fails if the layer is not installed, and resumes fail while it is unbound, so the re-arm cannot be forgotten.
  - B resumes a child it spawned with `tree.resume_child(child, agent)`, under a scope it holds. The resume is refused if the link's owner cancelled the child while B was down, and if the child finished rather than being stopped by a shutdown or crash.
  - `TreeNode::start` recovers before it binds the layer, so no parent resumes while recovery decides which parents to cancel. A failed start leaves the layer unbound.
  - A parent whose `AgentFinished` says cancelled (not shut down) triggers fan-out to its linked children that are still live.

## Limitations

- After A restarts, a later cancel of a normally finished parent's ancestors does not reach that parent's children: no run of the parent is left to watch.
- A cancel that the child's service rejects is reported with `CancelUndelivered` and is not retried.
- Each service keeps its links, outcomes and tombstones in memory and never prunes them.
- A service handles requests one at a time, so a slow factory or spawn delays cancels to it.
- A cancel for a child a service does not host is accepted from any sender and leaves a tombstone for that sender, so other services can grow a service's tombstones without bound.
- `Delivery::from` and a link's contents (`lineage`, `parent_service`) are only as authentic as the router. B's owner checks and any depth budget applied to a remote child trust the transport.

## Guarantees after this change

- **Local descendants.** Descendants whose token descends from an agent's token, including agents spawned `under` a scope it controls, are cancelled synchronously with that agent.
- **Remote descendants.** Descendants linked through `harness-tree` are cancelled once their runtime is reachable. A cancel whose fan-out has started is durable and is retried across restarts of either side.
- **Partitions.** Nothing is promised during a partition.
- **Shutdown and crashes** are not cancels.
