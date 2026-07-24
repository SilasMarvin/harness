# ISSUES — Known issues in the harness driver and core

Active tracker for the `ui` branch. Updated as issues are opened,
investigated, and resolved.

## Status legend

- **open** — known, unaddressed
- **in-progress** — actively being worked on
- **deferred** — acknowledged but explicitly out of scope for the
  current focus
- **resolved** — fixed in a specific commit (cross-reference)

## Active issues

### Product bugs

#### ISS-001 — `CancelReason::OwnerDropped` is never emitted
**Status:** resolved
**Severity:** high
**Affects:** customer-lens cancellation semantics
**Resolved in:** see ISS-012 for the resolution commit.

The runtime now propagates the `OwnerDropped` variant through
`CancelToken` (see ISS-012). The pinning test
`multi_agent_orchestrator.rs::owner_drop_emits_specific_owner_dropped_reason`
is un-`#[ignore]`d and passes.

**Historical context (pre-fix):** the runtime constructed
`Error::Cancelled(CancelReason::UserRequested)` at every
cancellation site (`crates/harness-core/src/session.rs:163, 229,
306`) regardless of the cancellation source. The `OwnerDropped`
variant was defined but never emitted. Callers reading
`AgentFinished.error` could not tell user-initiated cancellation
from owner-dropped cancellation.

---

#### ISS-002 — `Delta::Reasoning` deltas are silently dropped by the consumer
**Status:** resolved
**Severity:** medium
**Resolved in:** `d05a579` — `fix(core): emit ReasoningDelta live event; consumer accumulates reasoning into final content`

The provider stream consumer at `run_provider_stream` now
processes `Delta::Reasoning` events: it fires a new
`ReasoningDelta { agent, text }` event on the harness bus per
delta AND accumulates the text into a local buffer. On `Done`,
the consumer injects a `Block::Reasoning` into the final
`Content` if (and only if) `Done.content` doesn't already have
one (dedup against the OpenAI workaround at
`provider-openai/src/streaming.rs:200-211`).

Side effect: `ConversationPanel` now has a parallel
`in_flight_reasoning` field and handles `ReasoningDelta` events
the same way it handles `TextDelta` — reasoning is rendered
distinctly (`reasoning: ...` line) and updates live as it
streams.

Validation:
- 7 passed / 0 ignored in `multi_agent_orchestrator` (the
  existing 6 plus the new
  `scripted_provider_reasoning_deltas_drive_live_event_and_final_block`
  test which subscribes to the bus and asserts both the live
  event and the consumer-accumulated `Block::Reasoning`).
- OpenAI's 42 `assemble` tests pass without modification
  (SC-3 — dedup preserves byte-for-byte equivalence).
- 3 new tests in `ConversationPanel` covering in-flight
  accumulation, `TurnCompleted` flush, and cross-agent
  isolation.

---

#### ISS-003 — Drop-and-subscribe race: `AgentFinished` can be lost
**Status:** resolved
**Severity:** medium
**Resolved in:** `433971b` — `fix(core): drain dispatch on shutdown; AgentFinished is no longer dropped on drop`

The dispatch task at `crates/harness-core/src/event_bus.rs:188-228`
now drains pending events from the events mpsc with a 20 ms
timeout when the shutdown token fires, then breaks. The drain
processes any in-flight `AgentFinished` (and any other event
queued before the channel closed) before exiting. The 20 ms
bound keeps the `shutdown_observers_terminates_within_deadline`
test's 50 ms dispatch half-budget intact.

The pre-existing flake flagged in ISS-013 is resolved as a
side effect — that flake was the same race.

Follow-up: a multi-agent generalization test (see ISS-014) is
not yet covered by the single-agent regression test added in
`433971b`.

---

#### ISS-004 — Driver-side session types don't carry cancellation source
**Status:** resolved
**Severity:** medium
**Affects:** `TuiSession::request_cancel`, future driver cancellation APIs
**Resolved in:** see ISS-012 for the resolution commit.

The driver's `request_cancel` now calls `agent.cancel_with(CancelReason::UserRequested)`
on the typed `AgentRef::cancel_with`, so the per-agent
`CancelToken` carries the reason. The same `OwnerDropped` reason
flows through for `Harness::Drop` triggers, satisfying the
customer-lens distinction ISS-001 was missing.

---

### Test / QA gaps

#### ISS-005 — Multi-agent router→worker delegation is untested
**Status:** resolved
**Severity:** medium
**Resolved in:** `6ee6a1c` — `test(driver): end-to-end multi-agent router delegates to worker`

Added `crates/harness-driver/tests/multi_agent_orchestrator.rs::
multi_agent_router_delegates_to_worker`. The test:

- Builds a scripted worker provider that returns a known string
  (`"worker-done-42"`).
- Wraps the worker as `task_tool(worker_agent)`.
- Builds a scripted router provider that yields a `task` tool call
  (forcing the router's policy through the tool-call path)
  followed by a plain text reply that includes the worker's
  response.
- Spawns the router via `Harness::spawn`.
- Asserts the router's final answer contains the worker's
  response string.
- Asserts the bus lifecycle event ordering matches the
  task-tool's await semantics: `AgentSpawned(router)` →
  `AgentSpawned(worker)` → `MessageAppended(worker)` →
  `AgentFinished(worker)` → `MessageAppended(router)` →
  `AgentFinished(router)`.

Validation:
- `cargo test -p harness-driver --test multi_agent_orchestrator`:
  9 passed, 0 ignored.
- 5/5 deterministic runs of the new test alone.
- 5/5 deterministic runs of the full `multi_agent_orchestrator`
  suite.
- `tools` package tests continue to pass.

---

#### ISS-014 — Multi-agent drain test for the dispatch-task shutdown
**Status:** resolved
**Severity:** low (test coverage; the single-agent path is verified)
**Resolved in:** `7e781c1` (round-1 pressure-test fix on top of
`fc7a568`) — pins the N>1 dispatch-drain contract.

Added `crates/harness-driver/tests/multi_agent_orchestrator.rs::
multi_agent_drop_observers_all_finished_events` ("Test 6").
The test:

- Spawns N=8 agents concurrently with a single shared
  `GatedScriptedProvider` whose `gate: Arc<Notify>` is cloned
  into each agent.
- Subscribes to the bus BEFORE any agent is spawned.
- Waits for all N agents to be live (each emits a
  `MessageAppended` envelope).
- Drops the harness (owning clone), then calls
  `gate.notify_waiters()` to release all N join tasks in
  parallel.
- Collects `AgentFinished` envelopes through the bounded-receive
  loop (each `rx.recv()` wrapped in
  `tokio::time::timeout_at(deadline, rx.recv())`), then asserts
  the observed set of `AgentId` equals the spawned set —
  diagnostic distinguishes missing vs spurious IDs.

Validation:
- 5/5 deterministic runs of the new test alone.
- 10/10 across 15 consecutive runs of the full
  `multi_agent_orchestrator` binary (the 15-run stress check
  occasionally surfaced the pre-existing
  `request_cancel_propagates_user_requested_reason` and
  `bus_subscriber_observes_agent_finished_after_drop` flakes
  in OTHER tests — ISS-015 — not introduced by this commit).
- 104/2 in `cargo test -p harness-driver` (no regression).
- `mise check` exits 0.
- Public API surface unchanged.
- Doc-comment numbering Test 1-9 sequential, no duplicates
  (fixes pre-existing inconsistency from
  `handoff/iss-003-review.md` finding 2.1).

Pairs with the existing single-agent regression test from
`433971b` (the ISS-003 fix) to pin both the N=1 and N>1
dispatch-drain contracts.

---



The fix in `433971b` adds a single-agent regression test
(`bus_subscriber_observes_agent_finished_after_drop` in
`multi_agent_orchestrator.rs`) that pins the race fix in the
N=1 case. The thermonuclear review of that commit
(`handoff/iss-003-review.md`, finding 2.2) flagged that with
N agents and N concurrent `AgentFinished` enqueues,
`RuntimeShared` drops while N senders remain alive in join
tasks. The drain must wait for all N to flush. With a hostile
scheduler or slow I/O in `process()` (e.g., journal append),
this could exceed the 20 ms `DRAIN_TIMEOUT`.

**Why this isn't fixed in the ISS-003 commit:** the single-agent
case is well under the 20 ms bound; the multi-agent
generalization is a separate test and a separate investigation
of how drain time scales with N. Worth a follow-up.

**Reproduction (planned):**
```rust
// Pseudo-code; not yet implemented.
let harness = Harness::builder().try_build()?;
for _ in 0..16 {
    let handle = harness.spawn(/* scripted agent */).execute().await?;
    spawned.push(handle.id);
}
let mut rx = harness.subscribe();
drop(harness);
// Assert all N AgentFinished envelopes arrive within dispatch budget.
```

**Repro signature:** N concurrent agents, single `drop(harness)`,
all N `AgentFinished` events must reach subscribers within the
`DRAIN_TIMEOUT` bound.

**Workaround (if it becomes a real prod issue):** raise
`DRAIN_TIMEOUT` to a larger constant, or make it a `Duration`
parameter of `HarnessBuilder`. For now, the single-agent case is
fast enough that the test doesn't flake.

---
**Status:** resolved
**Severity:** low
**Resolved in:** `4d70aa4` — `test(frontend-tui): direct test for HarnessBridge::snapshot contract`

Added `crates/frontend-tui/tests/bridge.rs` (271 lines) with two
`#[tokio::test]` cases that pin the three-state contract through
the public `TuiBuilder::build` → `Tui::bridge()` path. The
`Tui::bridge()` accessor was added as a small companion API
change (mirrors the existing `Tui::quit_handle()` pattern).

Validation:
- 5/5 deterministic runs of `cargo test -p frontend-tui --test bridge`.
- `cargo test -p frontend-tui`: 25 passed, 0 failed.
- `cargo test -p harness-core` and `cargo test -p harness-driver`
  continue to pass (no regression).

---

---

### Process / tooling issues

None open. (ISS-007/008/009 were harness-host environment notes
about the pi-coding-agent subagent runner, not harness-code
issues, and were removed as out-of-scope for this repo.)

### Pre-existing on the branch

#### ISS-013 — Pre-existing flake in `multi_agent_orchestrator` test
**Status:** resolved (fully)
**Severity:** low (test reliability, not a product bug)
**Fully resolved in:** `14b10fd` (ISS-015 fix). The residual
flakiness tracked under ISS-013 had the same root cause as
ISS-015 (the `rx.resubscribe()` history-loss race); ISS-015's
fix resolves it.

The original `433971b` race (`AgentFinished` dropped on drop)
was fixed in that commit; the residual race tracked under
ISS-013 / ISS-015 is now also fixed.

---

#### ISS-015 — Workspace-level test flakes under `mise test` parallel load
**Status:** resolved
**Severity:** low (CI reliability; tests pass in isolation)
**Resolved in:** `14b10fd` — `test(driver, frontend-tui): stop using rx.resubscribe() in test helpers`

Two specific tests were flaky under `mise test` (full-workspace
parallel load):

- `crates/frontend-tui/tests/bridge.rs::bridge_snapshot_returns_some_for_live_none_for_unknown_and_finished`
- `crates/harness-driver/tests/multi_agent_orchestrator.rs::owner_drop_propagates_owner_dropped_reason`

Both failed ~5-10% of the time under `mise test` and 0% of the
time when run in isolation. Verified via `git stash` that the
flakiness reproduces on the baseline (without the most recent
commits), so the issue was pre-existing.

**Original hypothesis (refuted):** CPU-budget exhaustion under
full-workspace parallel load. The pattern did match that.

**Actual root cause:** `tokio::sync::broadcast::Receiver::resubscribe()`
returns a fresh receiver at the **current** broadcast position
with no history. Three test helpers (`observe_until_text_delta`
in two files; `await_agent_finished` in one) consume their
receiver parameter by value, forcing callers to pass
`rx.resubscribe()`. Between `execute().await` returning and the
resubscribe call firing, the dispatch task could broadcast the
agent's `TextDelta` / `AgentFinished` event. The freshly-
subscribed receiver had no record of it. The helper sat for
the full 5s deadline and panicked with `got []` (zero events
observed), which is the diagnostic distinguishing this race
from any other scheduling issue.

The race won more often under workspace-level parallel load
(test thread CPU-starved; agent task wins scheduler lottery)
but was present even in isolation in principle.

**Fix:** change the three helpers to take `&mut Receiver<...>`
instead of consuming `Receiver<...>`, and update all 7 call
sites to pass `&mut rx`. The original `rx` was subscribed
before the agent was spawned in every call site, so its
position is monotonic in real time; `rx.recv()` returns events
from that position forward, including any that fired before
the helper is called. No event loss.

**Validation:**
- 30/30 consecutive binary runs of `multi_agent_orchestrator`
  pass at 10/10 each (vs. 1/10 failing at baseline before the
  fix).
- 10/10 in-isolation runs of each formerly-flaky test:
  `owner_drop_propagates_owner_dropped_reason`,
  `owner_drop_emits_specific_owner_dropped_reason`,
  `request_cancel_propagates_user_requested_reason`.
- 10/10 in-isolation runs of the bridge test:
  `bridge_snapshot_returns_some_for_live_none_for_unknown_and_finished`.
- All prior fix commits still pass (`4ad8515`, `760e20f`,
  `d05a579`, `4d70aa4`, `433971b`, `6ee6a1c`, `fc7a568`).
- `grep -rn "\.resubscribe()" crates/` returns 0 matches
  (structurally impossible to revert).

**Indirectly resolved (same root cause):** Three additional
tests shared the buggy pattern and would have flaked
identically: `request_cancel_propagates_user_requested_reason`
(Test 3), `owner_drop_emits_specific_owner_dropped_reason`
(Test 4.5), `bus_subscriber_observes_agent_finished_after_drop`
(Test 5). Stress runs during ISS-014 had already surfaced
these flake candidates, all sharing the `got []` panic at
`multi_agent_orchestrator.rs:261`.

**Reproduction (historical):**
```bash
for i in 1 2 3 4 5 6 7 8 9 10; do
  mise test
done
# Expect 0-2 of 10 runs to fail on the tests above.
```
tests' `Notify`-gated assertions time out before they can observe
the events they expect.

**Reproduction:**
```bash
for i in 1 2 3 4 5 6 7 8 9 10; do
  mise test
done
# Expect 0-2 of 10 runs to fail on the two tests above.
```

**Why this isn't fixed:** fixing CPU-budget flakes under parallel
load usually requires either (a) running the affected binaries
sequentially (`--test-threads=1` per binary), (b) increasing
the test's timeout/deadline to be more tolerant of scheduler
jitter, or (c) reducing parallel work. None of these are
priority — the tests pass deterministically in isolation, and
`cargo test` (per-binary) is the typical development loop.

**Workaround (already in use):** `mise check` exits 0
consistently; per-binary `cargo test -p <crate>` is deterministic.
The full `mise test` workspace-level flakiness is a CI signal
issue, not a correctness issue.

**Pinning test:** none. The flakes are intermittent and
non-deterministic, so a regression test would itself be flaky.

---
and on a fast scripted provider the test can race the
provider's completion. The flakiness is bounded by the test
harness's race window, not by the production code. Fixing
this is a test-only change and was flagged as out of scope for
ISS-006 (which is `HarnessBridge::snapshot` coverage, not driver
test reliability).

**Workaround:** run the affected test in isolation:
```bash
cargo test -p harness-driver --test multi_agent_orchestrator owner_drop_propagates_owner_dropped_reason
```
which passes deterministically.

**Pinning test:** none — the flake is intermittent, not always
present. A deterministic test would require restructuring
`observe_until_text_delta` to use a `Notify`-based barrier
(analogous to the deterministic-barrier pattern from the ISS-002
work).

---
**Status:** resolved
**Severity:** low
**Resolved in:** `a1c2038`

Pre-existing drift that prevented `mise format --check` from passing
on any subsequent commit. Fixed in a base commit; not introduced by
today's work.

---

#### ISS-011 — Pre-existing unused-import warning at `session.rs:58`
**Status:** resolved (no current warning)
**Severity:** trivial
**Affects:** compiler hygiene

Originally flagged: harmless unused-import warning in
`crates/harness-driver/src/session.rs:58`. Not introduced today;
left in place because removing it would touch unrelated code.

**Resolved:** at current HEAD (`7e781c1`), line 58 of that file
is `use harness_core::CancelReason;` and `CancelReason` is **used**
at lines 1032, 1929, 2328 (passed into `cancel_with(CancelReason::UserRequested)`).
There is no current unused-import warning.

Verification:
- `RUSTFLAGS="--deny warnings" cargo check --tests --workspace --all-targets` → 225 crates compiled, 0 warnings.
- `cargo check --tests --workspace --all-targets` with default lints → 0 warnings.
- Across all 5 recent commits (`433971b` through `7e781c1`), line 58 was always the same `CancelReason` import and always used.

Either the original warning was transient (a refactor that briefly removed a caller) or the line number was always approximate. Either way, no current code change is needed. Issue closed.

---

### Documentation / messaging

#### ISS-012 — Phase 3 commit message (`f4b6e24`) over-claims `OwnerDropped` propagation
**Status:** resolved
**Severity:** low
**Affects:** git log accuracy
**Resolved in:** `760e20f` ("fix(harness-core): propagate CancelReason::OwnerDropped via CancelToken")

The `f4b6e24` SHA is preserved; the corrective commit is a follow-up
`docs:` change that closes the gap the Phase 3 commit message
over-claimed. The actual `OwnerDropped` propagation lives in
`760e20f`, which adds `CancelToken`, stamps the shared
`root_reason` on `Harness::Drop`, and threads the reason through
the three session cancellation arms. ISS-001, ISS-004, and ISS-012
are all resolved by `760e20f`.

---

## Resolved (for context — came from `thoughts.md`)

These were the original user-facing complaints from the agent's QA
pass that landed `thoughts.md`. All addressed in the three
commit batch that landed earlier today.

| Issue | Fixed in | Notes |
|---|---|---|
| `Harness::Drop` cancels on every clone drop | `4ad8515` | Gated on `dispatch.is_some()`. |
| `<think>` reasoning tags leaked into assistant prose | `8faedd8` | provider-openai splitter added. |
| No programmatic quit for production Tui | `cb185c9` + `d78d31f` | `Tui::quit_handle` then `TuiSession::quit_handle`. |
| No late-joining snapshot for `ConversationPanel` | `cb185c9` | `with_snapshot` constructor. |
| Verbose customer API / no runnable example | `cb185c9` | `examples/headless_smoke.rs`, `examples/tui_smoke.rs`. |
| `step_until_idle` misnamed | `cb185c9` | renamed to `drain_until_quiescent`. |
| No diagnostic report on failure | `cb185c9` | `DriverDiagnosticReport`. |
| Cancellation reason enum exists | `cb185c9` | enum defined; ISS-001 is the propagation gap. |

---

## Suggested ordering

If tackling these one by one, the highest-leverage cluster is
**ISS-001 + ISS-003 + ISS-004** — all rooted in the cancellation
path not carrying source information. ISS-001 and ISS-004 are
resolved; ISS-003 is partially addressed (the reason is now
observable in `AgentFinished.error` regardless of the race) but
the underlying race itself is still open.

Progress so far:
- ISS-001 ✓ (commit `760e20f`)
- ISS-002 ✓ (commit `d05a579`)
- ISS-003 ✓ (commit `433971b`)
- ISS-004 ✓ (commit `760e20f`)
- ISS-006 ✓ (commit `4d70aa4`)
- ISS-012 ✓ (commit `f4a9cad`)
- ISS-013 ✓ (commit `433971b`)

Remaining work:
1. ISS-005 — multi-agent router→worker delegation test (deferred).
2. ISS-014 — multi-agent drain test (just opened; see follow-up below).
3. ~~ISS-007/008/009~~ — removed as out-of-scope (harness-host env notes).
4. ISS-011 — trivial cleanup.
