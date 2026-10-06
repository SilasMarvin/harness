# Incremental outer tool results

Local follow-up based on published `d9a7c453b44bd53da9a42292aff54720b48ee590`.
No PR update, push, merge, Buddy pin change or deployment is part of this spike.

## Problem and proof

At concurrency one, dispatch starts fast A, then gated B, and waits to admit queued C.
It does not drain A while waiting, so A's completion telemetry is delayed. Every durable
result is additionally withheld until the entire batch and ownership cleanup finish.

The test-only source `5fabb88` reproduces this: `baseline-red.log` contains one expected
failure for missing early completion/persistence and one passing partial-resume test.
The initial implementation passes both (`focused-green.log`). The expanded suite passes
11 cases (`expanded-green.log`), including complete middleware output, reversed completion,
fatal tool errors, failed writes with owned-child settlement, cancellation and shutdown
during an admitted append, and a write that commits before reporting failure.

Final tested source is `f6ab1e4971791f16dfab0df1f0c6d05308afaf90`, tree
`f50eb7b90b38a91a9ef78474deefe19b5ff4c1bd`. Full workspace validation passes
**483 tests across 51 targets**, with no failures, ignores or filters. The affected
core/policy/provider suites separately pass 321 tests across 26 targets. The generated
Durability property runs 1,000 cases. Strict workspace Clippy, two doc tests, warning-free
rustdoc, workspace formatting and full-base diff checks pass. Execution uses macOS ARM64,
Rust 1.95.0, offline providers/localhost mocks, jobs=2, normal Hegel native setup and the
unchanged published guest SHA256 `1b725a77b4cf530f814690a677bca8c34db73adc01b91cadf2ee3b2c8037aa83`.

Historical failures remain under `spike/evidence/incremental-results`: the initial core
acceptance tests and generated oracle assumed aggregate tool messages; both now verify
split results. A full run initially lacked its evidence output directory. A later run
exposed four code-mode fatal-error cases that assumed successful agent joins; they now
assert typed shutdown/journal failures, durable outer results and no continued sampling.
A fixed test-authoring field-access error is also retained. Evidence packaging only removes
trailing EOF blank lines, without changing substantive output. `summary.json` maps every
attempt to its result. Final independent validation acceptance remains pending.

## Change

Dispatch admits at most the configured number of task futures, drains results while
admitting remaining calls, and appends each complete middleware result with `Session::push`.
Each append uses the existing shielded Writer, MessageAppended and Role::Tool/ToolResult
contract. No final aggregate or second durable ledger is added. ToolCallCompleted is emitted
after the individual append succeeds. Journal and shutdown tool errors stop continuation;
failure and cancellation abort/drain admitted tasks and settle invocation-owned children.

An uncertain write poisons the session and stops further appends. Its admitted Writer work
remains tracked; replay decides which IDs need repair. Fatal journal failures from task and
child cleanup are retained together. Completed native effects remain completed even when
an append fails. This is durable message admission, not transactional native execution.

## Compatibility

- Successful results now appear in observed completion order, one message per result.
  Cancellation/fatal interruption placeholders follow for unanswered IDs in original call order.
- Existing unanswered-call scanning and resume repair operate by ID across consecutive tool
  messages. A partially committed result is preserved; only missing IDs receive interruption.
- Checkpoint validation already accepts consecutive result messages and rejects unanswered
  calls. Context preparation and model sampling stay blocked until dispatch completes.
- OpenAI flattens either representation into one wire message per ToolResult. Anthropic maps
  consecutive tool messages to consecutive user messages, documented by its adapter as
  mergeable. New fixtures for both converters pass with reversed IDs, mixed success/error,
  canonical JSON plus a valid PNG, and JSON-looking literal text. No live provider
  compatibility claim is made.
- Collaborative::exit_on_tool scans the current turn's consecutive tool-message suffix so a
  successful terminal tool retains its meaning even if another result finishes later. Native
  registry membership and the tool terminal are unchanged.
- Journal and shutdown errors from the tool chain now fail the agent join after retaining
  the error result when journaling is healthy. They no longer become an ordinary successful
  dispatch. Cancellation caused by the agent/runtime keeps its existing cancellation contract.
- ToolCallRequested remains a model-request notification, not an execution-start notification.
  Nested code-mode native invocation telemetry and model-issued tool journal pairs are outside
  this change.

Each durable append serializes through the agent Writer. A slow journal delays draining,
admission and live notifications; it cannot be bypassed without weakening durability. Tool
or child cleanup that does not cooperate can still delay termination. Completed-result
messages may be visible while other calls or owned-child cleanup remain pending. Existing
observers are lossy; reliable UI recovery reads the journal.

## Focused commands

Builds use jobs=2 and the existing `/tmp/harness-wasm-spike-target` without copying caches.
`mise` is unavailable in this execution shell, so Cargo is called directly.

```sh
env -u DOCS_RS -u HEGEL_C_LIB_DIR -u OPENAI_API_KEY -u ANTHROPIC_API_KEY \
  -u ANTHROPIC_AUTH_TOKEN CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target \
  CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0 \
  cargo +stable test --locked --offline -j2 -p harness-core \
  --test incremental_results -- --test-threads=2 --nocapture
```

The terminal policy tests deterministically hold a sibling until the terminal result is
committed. A successful terminal finishes first and exits despite the sibling becoming
history.last; a failed terminal with a successful sibling continues; a prior-turn terminal
success does not end a current failed terminal turn. Registry membership and the terminal
implementation are unchanged. No persistent JS state, nested invocation event migration,
second completion ledger or observer/UI framework is added.

Generated declaration comments had trailing horizontal whitespace. The packaged .d.ts removes
that whitespace only; runtime/declaration-packaging.json records both hashes and the historical
commit preserving the raw output. The declaration generator and tested source are unchanged.
