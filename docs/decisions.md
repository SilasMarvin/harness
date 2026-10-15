# Decisions

Changes that were considered and not made, each with the reason. Deferred ones may come back with
a design; declined ones stay declined unless the reason stops holding.

## Deferred

- **A `Content` newtype with methods**, in place of `Vec<Box<dyn Block>>` and its free helper
  functions. It touches every provider and test for a gain in discoverability.
- **One receive path** in place of `Session::recv`, `Session::try_recv` and
  `Cx::wait_for_delivery`. The wait restarts the interruptible unit of work only through the
  agent's own `Cx`, which one path would have to keep.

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
- **Per-agent budgets.** A `Budget` counts what the chains it is layered on spend, so one layered
  on a single agent is that agent's budget.
- **`Harness::record`.** Every journaled event belongs to an agent, so custom events are recorded
  through that agent's `Cx::record`.
- **Journal migration helpers.** Old journals load as written: serialized fields keep their shape,
  and an unknown event loads as `Event::Unknown`.
- **`Provider::name`.** A provider is one model and output limit, and `Provider::model` names the
  model.
- **A fresh history per `Service` delivery.** `Service` keeps one conversation; a program that
  wants a fresh history per request spawns an agent for each.
- **A messaging toolkit.** No program needed one.
- **`Vm::eval`, or a narrower ban on code tools calling code tools.** A `Vm` runs programs only as
  a code tool's call, so every tool a program calls goes through the agent's tool chain.
- **Merging `harness-skills` into `harness-tools`.** A program that uses only skills would compile
  the file tools.
- **Renaming the journal helpers `history` and `usage` to `history_from` and `usage_from`.**
  Their argument, the records, already says what they read.
