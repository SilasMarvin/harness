# Shielded journal-write tracking candidate

Source-only checkpoint on `fix/tracked-journal-writes`, isolated from PR #1 head
`05d72fa73d7a5bdd7f62367d622b977d44bbf0f0` and the async ownership revision.
The focused native validation is complete; no pin or publication change is included.

Writer::write currently shields Journal::append with an untracked tokio::spawn.
If the caller is a canceled SpawnBuilder::execute, the SpawnReq tracker token can
disappear while the append remains admitted. Harness::shutdown can then release
the journal and close observers before the append returns and emits committed
events. This is a general runtime ownership defect, independent of Buddy policy.

The production change replaces that spawn with rt.tasks.spawn. The shield still
survives caller cancellation and holds the writer lock until append and observer
handoff finish. TaskTracker registers the task synchronously before spawning it.
The locked tokio-util 0.7.18 implementation permits spawning after close; close
only allows wait to complete when empty. Thus a still-tracked agent can create
its finish write on a closed tracker without deadlocking or a zero-task gap.
There is no admission API, public type, configuration or tool behavior change.

Tradeoff: shutdown now waits for admitted appends even if their original caller
was canceled. A Journal that never settles blocks shutdown. There is no timeout
or cancellation of the append because that could split committed journal events
from their observer handoff. Shutdown's public documentation now states this.

The new writer_shutdown regressions hold an append behind a release barrier and
drop the spawn future, then assert shutdown remains pending until release.
Successful commits must match observer events in exact order; failed writes
must emit nothing. Additional fixtures cancel a session message write and check
that nested finish works after tracker close, and check normal failed append
propagation. The 25 ms timeout checks only the held shutdown wait; the explicit
gate controls write progress. Both canceled-spawn regressions fail against the original bare spawn. All four pass with tracking; record (7), durability (19) and lifecycle (12) also pass, 42 tests total. Strict core Clippy, formatting and whitespace checks pass.
Gate entry and final shutdown waits have bounded deadlines; a release-on-drop
guard opens held appends on assertion failure. Independent source review found
no closed-tracker nesting or self-wait defect. Logs and a machine-readable summary are in evidence/writer-tracking. Independent final review of this evidence remains open.

Required evidence after the native build slot is released: run the two canceled
spawn fixtures against the original bare tokio::spawn to demonstrate failure,
restore the tracked spawn and run all four fixtures. Then run existing record,
durability and lifecycle tests, strict core Clippy and formatting checks. Use
locked offline resolution, jobs=2 and a dedicated small target. Independent
review must inspect the closed-tracker and finish paths before acceptance.
