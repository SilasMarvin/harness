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
**Status:** open
**Severity:** medium
**Affects:** non-OpenAI providers that emit reasoning deltas

At `crates/harness-core/src/session.rs:309`, the consumer match arm
is `ProviderEvent::Delta(Delta::Reasoning(_)) => {}` — empty body.
The comment above says "Reasoning deltas are surfaced as their own
`Reasoning` blocks in the final `Content`" but the code drops them.

The OpenAI provider compensates by accumulating reasoning inside its
own `Done` content, so this bug is invisible on the OpenAI path. A
non-OpenAI provider emitting `Delta::Reasoning` deltas loses them.

**Reproduction:** any scripted provider emitting
`ProviderEvent::Delta(Delta::Reasoning(_))` followed by a `Done` —
the reasoning text never reaches `MessageAppended`.

**Pinning test:** none — Test 1 in `multi_agent_orchestrator.rs` was
intentionally narrowed to the `Done.content` pipeline path to avoid
exercising this bug.

---

#### ISS-003 — Drop-and-subscribe race: `AgentFinished` can be lost
**Status:** open
**Severity:** medium
**Affects:** subscribers to the broadcast bus after `drop(harness)`

When a caller `drop(harness)`s mid-turn, the dispatch task exits on
`cancel.cancelled()` concurrently with the agent's join task pushing
`AgentFinished` to the events mpsc channel. If the dispatch task
drops its receiver first, broadcast subscribers see
`tokio::sync::broadcast::error::RecvError::Closed` instead of
`AgentFinished`.

**Why it matters:** observers can't reliably use the bus to detect
"agent finished due to harness drop." The current workaround is to
join on `AgentHandle` directly, which bypasses the bus entirely.

**Reproduction:** subscribe to the broadcast bus, spawn an agent,
`drop(harness)`. Race-prone: outcome depends on whether dispatch
exits before the join task's `events.send`.

**Pinning test:** none. Test 4 in `multi_agent_orchestrator.rs`
sidesteps this by joining on `AgentHandle`.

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
**Status:** deferred
**Severity:** medium
**Affects:** customer confidence in multi-agent flows

The deferred item from the original QA plan. The driver can probably
build a router→worker flow (scripted planner triggers scripted
worker via custom tool), but no integration test exercises the
pattern. Worth a follow-up if multi-agent flows are a real
customer path.

---

#### ISS-006 — `HarnessBridge::snapshot` has no direct test
**Status:** open
**Severity:** low
**Affects:** API coverage

`HarnessBridge::snapshot(agent_id)` at
`crates/frontend-tui/src/bridge.rs:95` is exercised only
transitively via `AgentHandle::snapshot()` in the new tests. The
bridge API itself has no direct assertion.

---

### Process / tooling issues

#### ISS-007 — Async subagent runner is broken in this environment
**Status:** open
**Severity:** medium (operational)
**Affects:** workflow throughput

The async runner process dies on spawn before any work, every time,
in this environment. Workers must run foreground, which blocks the
parent for the duration. Cost at least two timeouts (bundle commit
at 25 min, reasoning at 25 min).

Workaround: foreground `subagent(...)` calls with `maxRuntimeMs`
caps. No code fix possible from inside the harness repo — this is a
runtime/environment issue.

---

#### ISS-008 — Workers time out at 25 minutes on multi-file work
**Status:** open
**Severity:** medium (operational)
**Affects:** scope of work that can be delegated

Workers consistently hit the 25-minute ceiling on multi-file /
multi-crate changes in this codebase. Anything bigger than the
bundle commit needs to be scoped smaller (per-commit, not
per-feature) or finished by the parent after the worker times out.

---

#### ISS-009 — `thermonuclear-pressure-tester` is slow to produce findings
**Status:** open
**Severity:** low (operational)
**Affects:** review-loop turnaround

First 15-minute reviewer run produced 0 bytes. Second 7-minute run
also produced nothing. Third 5-minute run with a tighter prompt and
pre-created output directory worked. Default reviewer prompts
over-prescribe and under-deliver in this environment.

Workaround: short prompts (≤ 5 file inspections), explicit "be
terse, return findings only" instruction, pre-create output
directories.

---

### Pre-existing on the branch

#### ISS-010 — Rustfmt drift across 23 files on the `ui` branch
**Status:** resolved
**Severity:** low
**Resolved in:** `a1c2038`

Pre-existing drift that prevented `mise format --check` from passing
on any subsequent commit. Fixed in a base commit; not introduced by
today's work.

---

#### ISS-011 — Pre-existing unused-import warning at `session.rs:58`
**Status:** open
**Severity:** trivial
**Affects:** compiler hygiene

Harmless unused-import warning in
`crates/harness-driver/src/session.rs:58`. Not introduced today;
left in place because removing it would touch unrelated code.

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
path not carrying source information. One focused PR can fix all
three plus update the Phase 3 commit message (ISS-012).

After that cluster:
1. ISS-002 — separate fix in the consumer, narrow scope.
2. ISS-006 — quick test addition.
3. ISS-005 — bigger test if multi-agent is a real path.
4. ISS-007/008/009 — operational notes; no code fix.
5. ISS-011 — trivial cleanup.
