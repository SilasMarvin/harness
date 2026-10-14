# To do

## CI

- Run the CI workflow on every pull request once the repository is public: add `pull_request` to
  its triggers. It runs only on manual dispatch until then.

## API decisions

Each needs a design before code. The evidence is in
[exploration findings](docs/dev/exploration-findings.md).

- **Resolving interrupted calls on resume.** A resume answers every cut-off tool call with
  `interrupted`. `TaskTool` could resolve its call from its journaled child instead.
- **A rewind primitive with stable marks.** `checkpoint_context` works as rewind but re-journals the
  kept prefix and cannot drop a final answer without first appending the message that follows
  it.
- **A typed `ErrorReply`**, so a requester can tell a budget error from a cancel.
- **Interrupts are not journaled**, so a resume runs an interrupted input again.

## Considered and not done

- Deferred: a `Content` newtype with methods in place of `Vec<Box<dyn Block>>` and its free
  helper functions; it touches every provider and test for a gain in discoverability.
- Deferred: one receive path in place of `Session::recv`, `Session::try_recv` and
  `Cx::wait_for_delivery`, whose wait restarts the interruptible unit only through the agent's
  own `Cx`.
- Declined: renaming the event fields `turn` (the turn being attempted) and `tool_use` (the tool
  use id), since journaled events keep their wire format.
- Declined: one shared type for the messaging methods `Cx`, `Endpoint` and `AgentHandle` each
  have; it would add a concept to save repeated docs.

## Smaller

- Journal retention: no journal deletes or prunes records, and `Journal` has no contract for
  removing them.
- Unverified: switching to the Anthropic provider in the middle of a tool loop with thinking
  enabled fails with a 400 even through `LowerBlocks`, because the last assistant message must
  start with a thinking block.
- `Harness::abandon` can journal a second `AgentFinished` if another runtime resumes and finishes
  the agent between abandon's read and its append.
