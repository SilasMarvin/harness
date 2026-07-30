# Issues

Active cleanup tracker for the `ui` branch. These issues came from the
thermonuclear review of `main...HEAD` and are reviewed one at a time before
implementation.

## Status legend

- **proposed** — awaiting a decision
- **approved** — accepted for implementation
- **in progress** — being implemented
- **resolved** — implemented and validated
- **rejected** — intentionally not being implemented
- **deferred** — accepted, but postponed

## Review order

1. ISS-016 — Make the `EventStream` cursor contract coherent
2. ISS-017 — Correct and consolidate send semantics
3. ISS-018 — Remove implementation-history language from production docs
4. ISS-019 — Encapsulate the embedded TUI runtime boundary
5. ISS-020 — Decide whether TUI plugins receive observed-event metadata
6. ISS-021 — Remove the test-only downcast requirement from `Panel`
7. ISS-022 — Remove or connect observer lag bookkeeping
8. ISS-023 — Define focused-panel quit-key behavior
9. ISS-024 — Remove confirmed dead bindings

---

## ISS-016 — Make the `EventStream` cursor contract coherent

**Status:** resolved
**Severity:** high
**Affects:** `crates/harness-driver/src/stream.rs`

### Problem

The public documentation describes `cursor()` as the last observed sequence
and `events_since(cursor)` as an exclusive read. The implementation instead
returns the next sequence from `cursor()` and performs an inclusive
`sequence >= cursor` read. The `events_since` documentation contains both the
exclusive and inclusive contracts.

The raw `Sequence` API has already caused a real off-by-one misuse in
`tests/scenarios.rs`, which adds one to a cursor that is already the next
sequence. Sequence `0` is also both a valid first event and the empty/from-start
sentinel, forcing duplicated fail-closed special cases in session APIs.

### Proposed resolution

Separate event identity from read position with an opaque cursor:

- represent a cursor as `Start` or `After(Sequence)` without exposing raw
  cursor arithmetic;
- expose `checkpoint()` to capture the position after all currently observed
  events;
- expose an exclusive `events_after(cursor)` read;
- return the advanced cursor with each read batch so callers never add to a
  sequence themselves;
- track whether retention actually dropped events so `Start` is not confused
  with the valid event sequence `0` or with a stream whose first observed
  global sequence is greater than `0`;
- keep raw `Sequence` on `ObservedEvent` for diagnostics, journals, and
  cross-component correlation;
- provide a separately named retained-history diagnostic if callers need a
  best-effort snapshot after expiration.

Do not bind cursors to one `EventStream`: harness sequences are global and a
cross-stream checkpoint can be meaningful. Expiration should be determined by
observed retention loss, not cursor provenance.

### Acceptance criteria

- Public docs contain one exclusive, last-seen cursor model.
- Callers cannot perform cursor arithmetic through the normal API.
- Tests pin empty checkpoints, a real sequence `0`, streams whose first event
  starts above `0`, incremental reads, exact retention boundaries, expired
  `Start`, and returned batch cursors.
- Existing fail-closed APIs use the cursor outcome instead of special-casing
  raw sequence `0`.
- `mise check` and `mise test` pass.

### Resolution

Implemented `EventCursor::{Start, After}`, `EventStream::checkpoint()`, and
exclusive `events_after(cursor)` reads that return the advanced cursor. Added
`retained_start()` as the explicitly best-effort recovery path after expiration.
Session APIs and all driver callers now use typed checkpoints without normal
cursor arithmetic. Retention tracks actual dropped history separately from the
oldest global sequence.

Validation:

- `cargo test -p harness-driver`: 112 passed, 2 ignored.
- Formerly timing-sensitive cursor-expiration regression: 5/5 focused runs.
- `mise check`: passed.
- `mise test`: passed.

---

## ISS-017 — Correct and consolidate send semantics

**Status:** resolved
**Severity:** high
**Affects:** `crates/frontend-tui/src/bridge.rs`,
`crates/harness-driver/src/session.rs`

### Problem

`HarnessBridge::send` enqueues a fire-and-forget command, but its documentation
describes awaited mailbox delivery. `HarnessBridge::send_awaited` bypasses the
queue and performs awaited delivery directly. `TuiSession::send` contains
stale, duplicated documentation for both the former synchronous bridge
contract and the current awaited implementation.

Plugin authors therefore see two send paths with different guarantees and
misleading names.

### Proposed resolution

Keep two explicit operations because panel updates are synchronous, but route
both through one serialized bridge queue:

- `enqueue_delivery` returns after queue acceptance;
- `deliver` carries a one-shot completion and returns after one inbox push;
- both resolve the live agent before queueing so unknown-agent and
  mailbox-closed outcomes remain distinct;
- queue or drain loss returns a typed bridge-unavailable error;
- dropping an awaited caller after queueing does not cancel delivery.

Document inbox acceptance accurately; the mailbox is an unbounded deque and
does not provide backpressure.

### Acceptance criteria

- Every public delivery operation has one accurate guarantee.
- Names distinguish queue acceptance from inbox acceptance.
- Sequential panel and session deliveries share one ordering point.
- TUI and harness-only session outcomes are intentionally aligned.
- Tests cover success, unknown agent, closed mailbox, unavailable bridge,
  ordering, dropped waiters, and exactly-once delivery.

### Resolution

Implemented `HarnessBridge::enqueue_delivery` and `HarnessBridge::deliver` over
one `BridgeCommand::Deliver` queue. Awaited deliveries use a one-shot
completion; queue/drain loss maps to `BridgeUnavailable`, and
`ConversationPanel` reports synchronous enqueue rejection. TUI session sends
map bridge outcomes to the same accepted/unknown/closed result shape used by
harness-only sessions. Removed stale `send_awaited`, `Bridged`, review-round,
and backpressure language from the affected APIs.

Validation:

- `cargo test -p frontend-tui`: 46 passed.
- `cargo test -p harness-driver`: 112 passed, 2 ignored.
- `mise check`: passed.
- `mise test`: passed.
- `cargo clippy --workspace --all-targets -- -D warnings`: passed.

---

## ISS-018 — Remove implementation-history language from production docs

**Status:** resolved
**Severity:** medium
**Affects:** production source documentation across `harness-core`,
`harness-driver`, and `frontend-tui`

### Problem

Production comments and docs contain `Round N`, `Phase N`, previous-design,
review-fix, and future-plan language. Some of that history already contradicts
the current implementation, particularly around TUI delivery.

### Proposed resolution

Rewrite production comments around the present contract only: guarantees,
enforcement, failure behavior, and current constraints. Remove review-round,
phase, deleted-variant, and future-plan narratives. Keep phase labels only
where they organize the local steps of a test and improve readability.

### Acceptance criteria

- Production docs do not refer to review rounds or implementation phases.
- Comments do not describe deleted behavior or planned future behavior.
- Links and API claims resolve to current code.
- Test-only phase labels are retained only when locally useful.

### Resolution

Rewrote every production-source docblock that referenced `Round N`, `Phase N`, or
`Spec §N` to describe the present code only. Touched 19 source/test files plus
the journal-jsonl rehydration regression description; the harness-driver session
module lost 271 line changes because most of its history lived there. Renamed
multi-step test `Phase N` markers to `Step N` where they describe test
organization rather than project history. Two `Spec §N` references in
`frontend-tui/src/event.rs` and the journal-jsonl header were restated as
present-tense prose.

Validation:

- `rg -n 'Round [0-9]+|Phase 5|Phase 6|Phase 4.5|previous implementation' crates docs frontend-tui-spec.md`: 0 matches.
- `mise check`: passed.
- `mise test`: passed.
- `git diff --check`: passed.

---

## ISS-019 — Encapsulate the embedded TUI runtime boundary

**Status:** resolved
**Severity:** high
**Affects:** `crates/frontend-tui/src/runtime.rs`,
`crates/harness-driver/src/session.rs`

### Problem

The harness driver reconstructs the TUI event and render loop through public
low-level methods including `inject_harness`, `step_one`, `commit_commands`,
`dirty`, `panels_mut`, and `clear_dirty`. It also computes layout and iterates
runtime-owned panel storage. This exposes TUI internals and couples the driver
to rendering order, storage, dirty-state, and command-flush details.

### Proposed resolution

Define one backend-generic embedded-host boundary that owns event processing,
command application, layout, drawing, and dirty-state transitions inside
`frontend-tui`. The driver should provide events and a terminal backend rather
than manipulate panel storage or reproduce `Tui::run`.

### Acceptance criteria

- The driver does not access mutable panel storage.
- Live and embedded hosts share one stepping/rendering implementation.
- Command application and dirty clearing are runtime-owned invariants.
- The public embedded API is minimal and named around host operations rather
  than internal state transitions.

### Resolution

Added `Runtime::render(&mut Frame) -> bool` and `Runtime::step_and_render(&mut Frame) -> StepOutcome`
to capture the layout/draw/clear-dirty sequence behind one primitive.
Added `Runtime::should_redraw() -> bool` as the read-only predicate the
embedded host uses to gate `terminal.draw(...)` (TestBackend clears the
framebuffer on every draw, so unconditional draws erase content between
quiescent steps). Public `Runtime::dirty`, `clear_dirty`, `panels_mut`,
and the `embedded::compute_layout` re-export are all gone. `Tui::run` and
`TuiSession::step` now share one stepping shape: `step_one`/`commit_commands`
followed by a conditional `terminal.draw(|f| runtime.render(f))`.

Harness_rx draining and lag tracking stay in the driver. They are
session-level reactive concerns, not runtime internals.

Validation: `rg 'panels_mut|clear_dirty|compute_layout' crates/harness-driver/src`: 0;
`mise check`/`mise test`: passed (333 tests in 21 suites); `cargo clippy --workspace
--all-targets -- -D warnings`: passed.

---

## ISS-020 — Decide whether TUI plugins receive observed-event metadata

**Status:** resolved
**Severity:** medium
**Affects:** `crates/frontend-tui/src/event.rs`,
`crates/frontend-tui/src/runtime.rs`, `crates/harness-driver/src/session.rs`

### Problem

The harness produces `ObservedEvent` envelopes with sequence numbers, but the
TUI strips the envelope and sends plugins only `Arc<dyn HarnessEvent>`. The
driver keeps a second harness subscriber to retain sequence and lag
information. Plugins cannot establish cursors, detect gaps, or correlate UI
state with journal positions.

### Proposed resolution

Make an explicit architecture decision. If sequence and lag are part of the
plugin contract, preserve the observed-event envelope through `Event::Harness`.
If they are host-only concerns, keep them outside plugin dispatch and document
that boundary while removing accidental duplicate responsibilities from the
driver/TUI integration.

### Acceptance criteria

- The ownership of sequence and lag handling is explicit.
- The driver does not maintain a second event path solely because metadata was
  discarded unintentionally.
- Plugin-facing docs state whether delivery can contain gaps and how a plugin
  can respond.

### Resolution

The TUI broadcast path stays event-only: `Event::Harness(Arc<dyn HarnessEvent>)`
is the contract; bus-allocated sequences and lag outcomes live in
`harness-driver::stream::EventStream`. Plugins needing cursor-aware behavior
construct their own `harness.subscribe()` and read `ObservedEvent` directly.
The runtime comment at the harness-event branch and the `Event::Harness`
docblock now describe this contract in present-tense wording.

Validation: doc-only commit; `mise test` and `cargo clippy --workspace
--all-targets -- -D warnings` passed.

---

## ISS-021 — Remove the test-only downcast requirement from `Panel`

**Status:** resolved
**Severity:** medium
**Affects:** `crates/frontend-tui/src/panel.rs` and all `Panel`
implementations

### Problem

Every production `Panel` must implement `as_any`, but panel downcasts are used
only by tests. This adds test-driven boilerplate and a test inspection seam to
the production plugin contract.

### Proposed resolution

Remove `Panel::as_any`. Prefer tests against observable runtime and rendered
behavior. If structural inspection remains necessary, provide it through a
`cfg(test)`/`test-utils` seam rather than requiring every production plugin to
implement a downcast method.

### Acceptance criteria

- Production `Panel` implementations no longer implement test-only downcasting.
- Existing behavior remains covered through observable output or a gated test
  utility.
- The normal `frontend-tui` build does not expose panel inspection APIs used
  only by tests.

### Resolution

Removed `Panel: Any` supertrait and the `panel::test_utils::PanelDowncast`
extension trait entirely. Production `Panel` carries no inspection API.
Built-in in-crate tests rewrite to drive `panel.update(event, cx)` directly
with a hand-constructed `PanelContext`, reading private fields via the
test module. The plugin viewer's `update()` is split into private
context-free helpers; tests call those helpers without a `PanelContext`.
No production shape change, no new public test seam, no harness-driver
test migration.

Validation:

- `rg 'PanelDowncast|Panel: Any' crates/frontend-tui/src crates/plugin-subagent/src`: 0 hits.
- `cargo build -p frontend-tui`: passed.
- `cargo build -p plugin-subagent`: passed.
- `cargo test -p frontend-tui`: 46 passed.
- `cargo test -p plugin-subagent`: passed.
- `cargo test --workspace`: passed.
- `mise check`: passed.
- `mise test`: passed.
- `cargo clippy --workspace --all-targets -- -D warnings`: passed.

---

## ISS-022 — Remove or connect observer lag bookkeeping

**Status:** resolved
**Severity:** medium
**Affects:** `crates/harness-core/src/event_bus.rs`

### Problem

`ObserverQueue` maintains cumulative lag state behind a mutex and returns
per-push `LagInfo`, but production code ignores the returned value and reads
the cumulative state only in tests. Documentation claims the bus uses this
state for diagnostics even though it does not.

### Proposed resolution

Remove `LagInfo`, the cumulative lag mutex, `lagged()`, and related dead-code
allowances unless there is an approved production diagnostic consumer. Keep
the queue's drop-oldest behavior and test it through observable delivery. If
lag diagnostics are required, connect them to a real public or internal
consumer instead of preserving test-only state.

### Acceptance criteria

- No unused lag state or dead-code allowance remains in production.
- Documentation accurately states whether queue overflow is observable.
- Overflow and drop-oldest behavior remains covered by tests.

### Resolution

Dropped `LagInfo`, its cumulative mutex, the per-push return, and the
`lagged()` accessor. Lag now surfaces only via `EventStreamOutcome::Lagged
{ from, to }` from the stream layer; the queue's drop-oldest contract is
verified directly with a focused test (`overflow_drops_oldest_event`) and a
sibling `bounded_under_repeated_overflow` test.

Validation: `rg 'LagInfo|fn lagged' crates/harness-core/src` = 0;
`mise test` passed (333 tests); `cargo clippy --workspace --all-targets
-- -D warnings` passed.

---

## ISS-023 — Define focused-panel quit-key behavior

**Status:** resolved
**Severity:** medium
**Affects:** `crates/frontend-tui/src/runtime.rs`,
`crates/frontend-tui/src/builtins/conversation.rs`

### Problem

Runtime documentation says `q` and Escape quit immediately, but focused panels
receive input first. `ConversationPanel` consumes `q` as text and always
consumes Escape to clear input, including when the input is already empty.
The global quit bindings are therefore unreachable in the normal focused-chat
state. Existing quit tests do not include a focused conversation panel.

### Proposed resolution

Choose and document one input policy. Recommended behavior:

- `q` remains ordinary text while an input panel is focused;
- Escape clears non-empty input;
- Escape bubbles to the shell and quits when the input is already empty;
- double Ctrl+C remains the unconditional shell-level quit gesture.

Describe `q` and Escape as fallback bindings rather than immediate global
bindings.

### Acceptance criteria

- Focused and unfocused quit behavior is intentional and documented.
- Tests cover `q`, non-empty Escape, empty Escape, and double Ctrl+C with a
  focused conversation panel.
- Runtime comments match dispatch order.

### Resolution

User clarifier: `Ctrl+C` double-press is the only global quit gesture; `q`
and `Esc` are NOT global quits. Removed the `q`/`Esc` `request_quit()`
branch in `Runtime::direct()` step 4. Step 4 now only matches `Tab` for
focus cycling; if no panel consumes `q`/`Esc`, the runtime returns
`Handled::Ignored`. Reframed `Runtime::quit_requested` and `StepOutcome::Quit`
docblocks to list only the three real quit sources (Ctrl+C double-press,
quit handle, closed harness stream). Updated `frontend-tui-spec.md` §4 and
`examples/empty_loop.rs` module docs to drop `q`/`Esc` from the exit
description. Deleted `q_quits_immediately` and `esc_quits_immediately`
tests; added `q_does_not_quit` and `esc_does_not_quit` regression tests
pinning the corrected contract.

Validation: `rg 'KeyCode::Char.*q.*request_quit|KeyCode::Esc.*request_quit'`
= 0; `mise test` passed (333 tests); `cargo clippy --workspace --all-targets
-- -D warnings` passed.

---

## ISS-024 — Remove confirmed dead bindings

**Status:** resolved
**Severity:** low
**Affects:** `crates/frontend-tui/src/builtins/status_bar.rs`

### Problem

The `AgentSpawned` branch downcasts to `e`, increments a counter, and then
silences the unused binding with `let _ = e`.

### Proposed resolution

Use an `is::<AgentSpawned>()` check, matching the adjacent `AgentFinished`
branch, and remove the unused binding.

### Acceptance criteria

- The unused binding is gone.
- Status-bar behavior and tests are unchanged.

### Resolution

`status_bar.rs` `AgentSpawned` arm now uses `ev.as_any().is::<AgentSpawned>()`
to mirror the adjacent `AgentFinished` arm. No `let _` discard.

Validation: `rg 'let _ = e' crates/frontend-tui/src/builtins/status_bar.rs` =
0; behavior unchanged; `mise test` passed (333 tests); clippy passed.
