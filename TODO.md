# To do

## CI

- Build the code-mode guest (`mise run build-guest`) in CI and commit the result, instead of
  committing `crates/harness-codemode/guest.wasm` by hand. Today nothing checks that the binary
  matches `guests/codemode`.
- Run `cargo test -p harness-codemode --test declarations -- --ignored` in CI with `tsc` on
  `PATH`. Those tests check that the TypeScript code mode declares its tools with compiles; they
  are ignored by default because they need Node.

## API decisions

Each needs a design before code. The evidence is in
[exploration findings](docs/dev/exploration-findings.md).

- **Events as an enum.** Only core defines event types now, so `Event` could be a
  `#[non_exhaustive]` enum that subscribers `match`, instead of downcasting `Arc<dyn Event>`.
  Touches `Events`, `Journal::append`, `Record` and the journals' tagged JSON.
- **Two graceful stops.** `Signal::Interrupt` (sent with `interrupt(id)`, interpreted by the policy)
  and `AgentHandle::close` (refuses later sends) overlap. Keep one; `close` makes late sends fail
  loudly, `interrupt` is the only stop a holder of just an id has.
- **The model is set in two places.** A provider's `default_model` and `ModelParams::model` both
  carry it, and `ModelAttempt.model` is `None` when the default applies, so a UI cannot show which
  model ran.
- **`resume_from` with `inbox` fails at run time.** A `Harness::resume(id, agent)` builder without
  `inbox` would make the combination a type error.
- **Resolving interrupted calls on resume.** A resume answers every cut-off tool call with
  `interrupted`; a per-tool hook on `DynTool` could supply the real result, with `TaskTool`
  resolving through its journaled child.
- **A lossless stream scoped to one run**, for UIs that render one agent's output, built on
  `Harness::subscribe`.
- **A rewind primitive with stable marks.** `checkpoint_context` works as rewind but re-journals the
  kept prefix and cannot drop a final answer.
- **Request cycles.** Two agents requesting each other from tool calls wait out their timeouts.
- **`Session::records()`**, so a policy reads its own durable records on resume.
- **A typed `ErrorReply`**, so a requester can tell a budget error from a cancel.
- **`Stop` for a finished parent**, and cancelling an agent by id.
- **Changed instructions or name on resume**: fail, or apply them.
- **Wrapping policies cannot act after the inner policy returns**, because `Policy::run` takes the
  `Session` by value.
- **`Service` drops `Delivery::from`**, so a group-chat agent cannot tell who spoke.

## Smaller

- Journals disagree on the first sequence number: JSONL and `MemoryJournal` start at 0, SQLite
  at 1.
- One integer type per quantity: tokens are `u64`, `usize` and `u32` in different places; depth is
  `usize` for agents and `u32` for tool nesting.
- On macOS a process spawned while a locked file closes briefly shares the lock. The SQLite
  journal deletes its lock files before releasing them; the JSONL journal's lock on its own file
  can still refuse a reopen in that window.
- Failed attempts' usage is lost: providers report usage only on success.
- `Delta::ToolInput` for streaming tool arguments; closing out an orphaned sub-agent without
  running it.
