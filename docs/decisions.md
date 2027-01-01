# Decisions

Changes that were considered and not made, each with the reason. Deferred ones may come back with
a design; declined ones stay declined unless the reason stops holding.

## Deferred

- **A `Content` newtype with methods**, in place of `Vec<Block>` and its free helper functions.
  It touches every provider and test for a gain in discoverability.
- **One receive path** in place of `Session::recv`, `Session::try_recv` and
  `Cx::wait_for_delivery`. The wait restarts the interruptible unit of work only through the
  agent's own `Cx`, which one path would have to keep.
- **Stopping sub-agents as a shutdown does when their parent's journal fails.** They are cancelled,
  so one whose parent another runtime has taken over can finish with `Cancelled`, its calls in
  progress answered `cancelled`. Resuming it loses that step and nothing else, as `Cx::resume` says.
  The cause a failed write gives is the kernel's, so changing it changes the proofs.

## Declined

- **A rewind primitive with stable marks.** `Session::checkpoint_context` already rewinds, and
  rewinding context is not a pattern the library builds for.
- **Renaming the event fields `turn` (the turn being attempted) and `tool_use` (the tool use
  id).** Journaled events keep their wire format.
- **Marking a tool exclusive among a reply's concurrent calls.** Tools that must not overlap share
  a lock.
- **Retry by default.** `Retry` is a layer the caller adds with its settings stated.
- **One shared type for the messaging methods** that `Cx`, `Endpoint` and `AgentHandle` each
  have. It would add a concept to save repeated docs.
- **`layer_*_inner` methods.** A spawn middleware already adds layers to `SpawnReq::agent`, and
  those run innermost.
- **A `Harness::chat` helper.** The `service-chat` example covers it.
- **grep and glob tools.** An application adds the search tools it wants as typed tools, as the
  `em` showcase does with `git grep`.
- **Path confinement in the file tools.** Sandboxing is a non-goal of the spec; a tool middleware
  confines paths where an application needs it, as the `fan-out` showcase does.
- **Stale-write detection in the file tools.** The file tools do not coordinate with other writers,
  and say so; a tool middleware can add a check.
- **Per-agent budgets.** A `Budget` counts the tokens of the model calls through the chains it is
  layered on, so one layered on a single agent's model chain is that agent's token budget. Its
  depth and live-agent limits are checked against the whole runtime by construction.
- **`Harness::record`.** Every journaled event belongs to an agent, so custom events are recorded
  through that agent's `Cx::record`.
- **Resuming an agent's sub-agents with it.** `Harness::resume` resumes one agent, under the
  runtime. It was the only way to resume once agent trees no longer spanned runtimes, when a
  resumed sub-agent had no live parent to run under. `Cx::resume` gives it one, and leaves it to the
  call that needs the sub-agent, which knows its `Agent` and whether its work is still wanted.
- **Refusing a `Cx::resume` of a sub-agent that another call of the agent spawned.** Going on with
  an earlier sub-agent in a later call, with a new prompt, is a use of it. The program chose the id.
- **Journal migration helpers.** Old journals load as written: serialized fields keep their shape,
  an unknown event loads as `Event::Unknown`, and an event that a build must understand says so
  under `needs`.
- **`Provider::name`.** A provider is one model and output limit, and `Provider::model` names the
  model.
- **A fresh history per `Service` delivery.** `Service` keeps one conversation; a program that
  wants a fresh history per request spawns an agent for each.
- **A messaging toolkit.** No program needed one.
- **`Vm::eval`.** A `Vm` runs programs only as a code tool's call, so every tool a program calls
  goes through the agent's tool chain.
- **A narrower ban on code tools calling code tools.** A code tool refuses every call a tool makes
  to it, from a program or not. Each run gets a fresh instance and the full `VmLimits`, so a
  program that could start another run would multiply its memory, fuel and call limits by the
  nesting.
- **Merging `harness-skills` into `harness-tools`.** A program that uses only skills would compile
  the file tools.
- **Renaming the journal helpers `history` and `usage` to `history_from` and `usage_from`.**
  Their argument, the records, already says what they read.
- **Renaming `AgentUsage` to `UsageTotal`.** It is what `AgentHandle::usage` reports for one
  agent; a sum over a journal's records has the same fields and needs no second name.
- **A `Skills::tool()` method, or a `Tool` suffix on `Skills`.** The catalog is the `read_skill`
  tool, as its first doc line says; a separate tool value would be a second handle on the same
  catalog.
- **A map of metadata on a message.** `Message::id` is enough: a program keeps what it knows of a
  message in its own store, or in a `Cx::record` event, under that id.
- **The tag `document` for `Block::Document`.** Its tag is `attached_document`. A block tagged
  `document` is a custom one in the form of the Anthropic API, which journals already hold and which
  can say more than `Document` does, such as whether to cite it.
- **Images kept elsewhere in a code tool's `image()`.** It takes only bytes. A program is written by
  the model, and one that could name a URL or a reference could have the harness fetch it.
