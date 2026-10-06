# Ownership source checkpoint

This API candidate is undergoing independent review and runtime validation.
The separately named harness_async_guest.wasm has compiled and the adapted
offline runtime suite passes; the older artifact remains preserved.

The library-level defect relevant to async tools is lifetime ownership: an
AgentHandle deliberately detaches on Drop, while a tool future can be aborted.
TaskTool should own its child for the call lifetime. Registering ownership only
after execute returns also misses middleware that suspends after the terminal
created a child. Separately, Session::dispatch currently aborts tool futures;
there is no opportunity inside an aborted future to await child cleanup.

The candidate adds:

- AgentHandle::lease(): an opt-in cancellation lease with a completion receiver.
  Drop signals cancellation; wait observes completion after durable finish and
  route release. AgentHandle's detach-on-drop contract is unchanged.
- OwnedAgents: a caller-sized bounded collection of leases and in-flight spawn
  reservations. cancel closes admission and signals cancellation;
  cancel_and_wait returns all child outcomes without deciding tool error policy.
- Cx::owned_agents(max): register a scope with the outer full-chain invoker so
  Session retains it across tool abortion. Install the scope in invocation
  extensions for non-detached spawned descendants to inherit it.
- Spawn-terminal reservation/registration before a middleware can lose the
  returned handle. Cleanup waits for previously admitted spawn reservations.
- Session cleanup after normal dispatch or cancellation. Expected child cancel
  and ordinary child tool failures can already be represented by the call;
  cleanup propagates journal failures and shutdown rather than losing them.
- TaskTool holds a local lease and preserves Journal alongside Cancelled and
  ShutDown when reporting child failure.

Review corrections: leases and final outcomes remain in the scope during waits,
so cancellation/retry and concurrent waiters cannot lose a child or a delayed
journal error. Waiters clone completion receivers and reserve notifications for
all listeners before checking state. TaskTool installs a local scope before
execute, including ordinary standalone calls. The local scope registers each
child with inherited scopes; closing it cancels its subtree without closing
sibling scopes. The dispatcher likewise retains scopes during cleanup.

Compatibility tradeoffs: every agent acquires a small completion watch channel;
leases retain a shared final message or error until released. TaskTool abort now
cancels its child instead of allowing it to continue under the parent agent.
OwnedAgents bounds retained completed leases as well as active reservations, so
fatal child outcomes stay available at cleanup. Detached spawns explicitly
escape the opt-in scope. Cleanup waits for cooperative policies and journals;
there is no deadline-based abandonment or forced abort of durable agent finish.
These are general mechanisms; there is no Buddy policy or configuration here.

Regressions cover lease completion after dropping a handle, the spawn
middleware race, capacity/closed admission, detached exclusion, journal failure,
shutdown cause, cancellation/retry with concurrent waits and delayed journal
failure, and TaskTool call abortion before middleware returns a child handle
both directly and through dispatch, plus inherited descendant settlement. The
full async workspace run passes all eight ownership tests and all thirteen
TaskTool tests. Final independent review remains required before acceptance.

The startup Writer shield is a separate confirmed runtime tracking defect. It
is not changed by this ownership checkpoint and must have its own focused
commit and barrier evidence. No pin or publication changes are included.
