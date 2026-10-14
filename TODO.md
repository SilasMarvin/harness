# To do

## CI

- Add CI running the gates: `cargo +nightly fmt --all --check`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `cargo test --workspace --all-targets`, `cargo test --workspace
  --doc` and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`. There is no CI yet.
- Build the code-mode guest (`mise run build-guest`) in CI and commit the result, instead of
  committing `crates/harness-codemode/guest.wasm` by hand. Today nothing checks that the binary
  matches `guests/codemode`.
- Run `cargo test -p harness-codemode --test declarations -- --ignored` in CI with `tsc` on
  `PATH`. Those tests check that the TypeScript code mode declares its tools with compiles; they
  are ignored by default because they need Node.

## API decisions

Each needs a design before code. The evidence is in
[exploration findings](docs/dev/exploration-findings.md).

- **Stopping a long-lived agent's turn without ending it.** `Service` reads its inbox only between
  turns, so a close takes effect after the turn, and ends the service; `AgentHandle::cancel` ends
  the agent at once. A UI's stop button has no way to abandon the current turn and keep the
  conversation, short of resuming from the journal.
- **The model is set in two places.** A provider's `default_model` and `ModelParams::model` both
  carry it, and `ModelAttemptStarted.model` is `None` when the default applies, so a UI cannot
  show which model ran.
- **`resume_from` with `inbox` fails at run time.** A `Harness::resume(id, agent)` builder without
  `inbox` would make the combination a type error.
- **Resolving interrupted calls on resume.** A resume answers every cut-off tool call with
  `interrupted`; a per-tool hook on `DynTool` could supply the real result, with `TaskTool`
  resolving through its journaled child.
- **A lossless stream scoped to one run**, for UIs that render one agent's output, built on
  `Harness::subscribe`.
- **A rewind primitive with stable marks.** `checkpoint_context` works as rewind but re-journals the
  kept prefix and cannot drop a final answer without first appending the message that follows
  it.
- **Request cycles.** Two agents requesting each other from tool calls wait out their timeouts.
- **`Session::records()`**, so a policy reads its own durable records on resume.
- **A typed `ErrorReply`**, so a requester can tell a budget error from a cancel.
- **`Stop` for a finished parent**, and cancelling an agent by id.
- **Changed instructions on resume are ignored silently**: fail, or apply them. A changed name is
  applied.
- **Wrapping policies cannot act after the inner policy returns**, because `Policy::run` takes the
  `Session` by value.
- **`Service` and `Collaborative` drop `Delivery::from`**, so a group-chat or swarm agent cannot
  tell who spoke.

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
- `Endpoint::recv` waits for a delivery or a close and nothing else, so a receive loop does not
  end on shutdown; it needs its own timeout or select.
- Journal retention: no journal deletes or prunes records, and `Journal` has no contract for
  removing them.
- `write_file` and `edit` replace a file with a new one, which keeps owner, group and mode but not
  ACLs, extended attributes or security labels.
- Unverified: the Anthropic provider sends unsigned `Thinking` blocks back, which the Anthropic API
  itself may reject with a 400 (MiniMax accepts them).
- The JSONL journal accepts telemetry events; the SQLite journal refuses them.
- `TaskTool` does not expose a worker's id, so a coordinator cannot message its workers.
- Every copy of an agent a `TaskTool` spawns shares its `ScriptedProvider`, so scripting several
  workers needs a provider that picks a script per prompt.
