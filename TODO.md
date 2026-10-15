# To do

## CI

- Run the CI workflow on every pull request once the repository is public: add `pull_request` to
  its triggers. It runs only on manual dispatch until then.

## Considered and not done

- Deferred: a `Content` newtype with methods in place of `Vec<Box<dyn Block>>` and its free
  helper functions; it touches every provider and test for a gain in discoverability.
- Deferred: one receive path in place of `Session::recv`, `Session::try_recv` and
  `Cx::wait_for_delivery`, whose wait restarts the interruptible unit only through the agent's
  own `Cx`.
- Declined: a rewind primitive with stable marks; `checkpoint_context` already rewinds, and
  rewinding context is not a pattern the library builds for.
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
