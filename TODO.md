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

## Smaller

- Journal retention: no journal deletes or prunes records, and `Journal` has no contract for
  removing them.
- Unverified: switching to the Anthropic provider in the middle of a tool loop with thinking
  enabled fails with a 400 even through `LowerBlocks`, because the last assistant message must
  start with a thinking block.
- `Harness::abandon` can journal a second `AgentFinished` if another runtime resumes and finishes
  the agent between abandon's read and its append.
