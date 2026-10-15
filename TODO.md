# To do

## CI

- Run the CI workflow on every pull request once the repository is public: add `pull_request` to
  its triggers. It runs only on manual dispatch until then.

## Designs to build

Approved in direction; each still needs its design written before code.

- **Interrupt semantics.** Journal interrupts so a resume does not run an interrupted input again;
  an interrupt may carry a message; a reply cut off by an interrupt is kept, marked interrupted;
  `Chat` and `StructuredOutput` treat `Interrupted` as the end of a turn rather than a failure;
  "finish now" for an inbox-driven agent is close plus interrupt; a resume resolves an
  interrupted `TaskTool` call from its journaled child. A resumed `Service` re-serves a restored
  message with no requester, so a client that also retries is answered twice: the journal does
  not record whether a restored message was a request.
- **A typed `ErrorReply`**, so a requester can tell a budget error from a cancel.
- **Restart-surviving `Budget`**: on resume, rebuild what was spent from journaled
  `ModelCallCompleted` events.
- **Spawn with a chosen `AgentId`**, failing when the journal already holds it, so "one agent per
  document" can be claimed atomically across processes.
- **Events for nested tool calls**: `Cx::invoke_tool` sends no tool-call events, so code mode's
  calls and tools calling tools reach a UI only through a custom middleware.
- **Runtime introspection**: list live agents with name, parent, detached and idle state; say in
  `AgentSpawned` whether an agent is detached; an event when an interrupt lands; wait for the next
  of several agents to finish (`AgentHandle::join` takes `&mut self`, and a lagging subscription
  can drop `AgentFinished`).
- **Journal retention**: no journal deletes or prunes records, and `Journal` has no contract for
  removing them. Lowest priority.

## Open decision

- **A rewind primitive with stable marks.** `checkpoint_context` works as rewind but re-journals the
  kept prefix and cannot drop a final answer without first appending the message that follows
  it. Worth building only if rewinding context is a pattern the library supports first-class.

## Considered and not done

- Deferred: a `Content` newtype with methods in place of `Vec<Box<dyn Block>>` and its free
  helper functions; it touches every provider and test for a gain in discoverability.
- Deferred: one receive path in place of `Session::recv`, `Session::try_recv` and
  `Cx::wait_for_delivery`, whose wait restarts the interruptible unit only through the agent's
  own `Cx`.
- Declined: renaming the event fields `turn` (the turn being attempted) and `tool_use` (the tool
  use id), since journaled events keep their wire format.
- Declined: marking a tool exclusive among a turn's concurrent calls; tools that must not overlap
  share a lock.
- Declined: retry by default; `Retry` is a layer the caller adds with its settings stated.
- Declined: one shared type for the messaging methods `Cx`, `Endpoint` and `AgentHandle` each
  have; it would add a concept to save repeated docs.
- Declined earlier: `layer_*_inner` (a spawn middleware places a layer innermost); a
  `Harness::chat` helper (the `service-chat` example covers it); grep, glob, path-confinement and
  stale-write tools; per-agent budgets; `Harness::record`; journal migration
  helpers; `Provider::name`; a fresh context per `Service` delivery; a messaging toolkit; `Vm::eval`
  or a narrower ban on code tools calling code tools.

## Smaller

- Neither `Agent` nor `AgentHandle` exposes the agent's name.
- `StructuredOutput::parse` takes a `Message`, not the `Delivery` a request returns.
- `write_file` returns no diff, and no diff helper is exported, so middleware that reports writes
  depends on `similar` itself.
- `resolve_path` is a method on each file tool and does not normalise `..`, so middleware that
  confines paths holds a tool to resolve them and normalises again.
- A turn-cap error is told apart from other budget errors only by `limit == "turns"`.
- `AgentHandle::usage` covers one agent, not its sub-agents; a lead's total needs a model
  middleware that meters every call.
- The Anthropic stream parser keeps unknown block types but still fails on unknown delta types
  (such as `citations_delta`).
- Unverified: moving an agent to the Anthropic provider in the middle of a tool loop with
  thinking enabled, by resuming it on that provider or replacing the provider in model middleware,
  fails with a 400 even through `LowerBlocks`, because the last assistant message must start with
  a thinking block.
