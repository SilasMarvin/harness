# Local async / Writer integration candidate

Frozen async input: commit `84d4d73edede6a9eb8c01bc442bba350e0406ab0`,
tree `b0f5af8ce27646078389ed93fd543c4355f0a75a`.
Separate Writer evidence input: commit
`901a0fe4e2770025c1b7cdb1c13d59cb3866eb60`, tree
`60ded55eaad19e45b558ed04ad74d647202d6005`.
Writer tested source: `385d044cf0b375b85b45476cbcf9b9edd62b0255`, tree
`b7ab3af29f538ac6dabe968be47be1ccfe4416f4`.

The isolated `spike/async-writer-integration` checkout preserves all three
Writer commits separately, with cherry-pick provenance:

| Original | Combined graph | Purpose |
| --- | --- | --- |
| `82d6e515017f458f4dca8a09915852c9fc6cefe2` | `6e3696e2fa0d9ba9ac8e008650919c1b5d79fe54` | Track shielded Writer tasks |
| `385d044cf0b375b85b45476cbcf9b9edd62b0255` | `92e433d099ec4788667e0c4334aa97cc901a663d` | Bound test waits; release failed fixture gates |
| `901a0fe4e2770025c1b7cdb1c13d59cb3866eb60` | `2b0d7abf8459934927aa32a6b419df82f544e4bd` | Preserve focused evidence |

Combined source/evidence input is `2b0d7abf8459934927aa32a6b419df82f544e4bd`,
tree `f18c79af902735c655f5c62e21199f5cf6753f6f`. The original frozen async
checkout and Writer checkout are untouched. There is no push, PR update,
merge, deployment or Buddy pin change. New validation logs live in
[evidence/async-writer-integration](evidence/async-writer-integration).
Historical summaries elsewhere identify their own earlier source; they are not
claims about this combined graph.

Writer changes one execution mechanism: it registers admitted shielded append
work with the runtime tracker before spawning. Shutdown waits for those tasks
before releasing the journal and closing observers. Caller cancellation still
allows an admitted append and its observer handoff to finish. Test hardening
uses two-second gate-entry/final-settlement bounds and release-on-drop guards.
The 25 ms pending assertion is controlled by an explicit unreleased append gate.
The original bare-spawn regression has two expected failures; the accepted
Writer candidate has four Writer and 38 existing core tests passing.

## Exact semantics and remaining limits

- Code native functions return actual Promises. Serial await and independent
  native/TaskTool overlap are supported. One Store and QuickJS owner pumps jobs
  and settles replies by id through the full Cx middleware chain.
- At top-level settlement, queued guest continuations stop. Pending native
  futures are dropped/canceled, queued replies are discarded, and successful
  results include an explicit notice. Floating calls are not implicitly awaited.
  Native effects completed before an error remain. Partial script output is lost
  on script failure. Shielded durable writes remain runtime-owned and may finish
  after their initiating tool future is canceled; shutdown waits for them.
- Non-detached TaskTool children attach ownership before spawn middleware can
  suspend after the terminal. Normal cleanup and dispatcher abort wait for
  owned child durable finish and route release. Finished leases count toward the
  32-agent execution scope; explicit detached children escape it. Ordinary
  standalone TaskTool does not add an arbitrary descendant-count ceiling.
- The two-second startup deadline covers VM execution and owned native futures,
  not synchronous module compilation or subsequent child/journal settlement.
  Cooperative fuel yields keep Tokio responsive. An uncooperative native future
  can block while polled, and an uncooperative child policy or Journal can delay
  cleanup/shutdown indefinitely. Writer adds no forced append cancellation or
  timeout, because committed events must reach observers in journal order.
- Default guest limits: 64 MiB QuickJS heap, 128 MiB WASM linear memory,
  256 KiB QuickJS stack, 512 KiB WASM stack, two billion fuel yielding every
  100,000 instructions, and 100,000 Promise jobs. There are at most eight
  retained pending calls/queued replies and 32 total native admissions.
- The 8 MiB aggregate budget counts retained serialized arguments and encoded
  queued replies. It is not a process-RSS cap and does not include all Rust
  Value/container overhead, compiled modules, child histories or native-tool
  allocations. Each source/argument is at most 64 KiB; a native completion bridge
  envelope is at most 4 MiB. The final guest return envelope is separately
  bounded by six times the output ceiling plus 256 bytes for JSON escaping. Host encoding preflights canonical content before copying it.
  Native allocations and independently spawned native work remain tool-owned.
- Output is bounded to 4 MiB and 1,024 blocks, with at most 32 images, each
  at most 2 MiB decoded. Diagnostics are bounded to 4 KiB. Per-call limits can
  lower startup ceilings. Images are checked for MIME/base64/size/signatures,
  not fully decoded; media boundary fixtures use signature payloads.
- Canonical Content is the only native result path. Singleton Json becomes its
  value in JS; Text stays a string; mixed blocks become an ordered array.
  Images require explicit image(). Journals retain Json while model adapters
  render compact text. Output validators receive Content and optional Draft-7
  schema checks use its programmatic projection. Schema-derived Promise<T>
  declarations retain descriptions but are conservative for refs/compositions;
  JavaScript is not type-checked and actual Pi integration is not implemented.
- Cancelled/ShutDown/Journal errors prevent guest catch/allSettled from turning
  the code invocation into success and preserve their Rust error kinds through
  the tool chain. Outer cancellation can abort middleware before its post-call
  code returns; dispatch still appends paired canceled/interrupted outer results.
  This adds no new generic policy for stopping an agent on a tool error.
- No WASI, Node, require, fs, fetch, process or timer global is installed. The
  clock and two tool imports are the only imports. Bash is an explicit, otherwise
  unconfined host capability. Fixtures run printf in a temporary directory.
  Frozen common intrinsics protect helpers and change monkey-patching semantics.
- Native terminal-tool policies such as exit_on_tool see only outer calls;
  consumers must exclude those native capabilities until defining their
  semantics. There is no terminal-tool framework, persistent JS store,
  discovery, observer/UI migration or production sandbox audit in this spike.

Independent async/Writer source review remains a gate. Linux ARM64 library
compilation is evidence of compilation only; runtime tests run on macOS ARM64.

## P2 correction and final validation

Source `30dd52315e1aedb74272eb223cde608bd3b923a0`, tree
`74c337a148f2c366a49077f7c2693916dae3bf64`, adds the post-serialization
rejection/overflow check. A getter or toJSON that eagerly rejects a Promise,
or calls a settled native binding and ignores its rejected Promise, now fails
the code invocation. The check observes retained tracker state, does not drain
new jobs, and does not invoke the output getter/toJSON again. Handled rejections
remain handled; their queued callbacks are discarded with the existing notice.

The new regression fails against frozen guest SHA256 `af63cce8...`; all eight
probes pass with the rebuilt guest. Final combined validation passes **467 tests
across 50 targets**, with no failures, ignores or filters. The 50 affected core
tests also pass separately. Strict workspace and guest Clippy, two doc tests,
warning-free rustdoc, workspace/guest formatting, native Rust 1.91 and Linux
ARM64 library compile checks pass. The latter is not Linux runtime execution.

The rebuilt guest is **1,350,885 bytes**, SHA256
`1b725a77b4cf530f814690a677bca8c34db73adc01b91cadf2ee3b2c8037aa83`.
Its imports remain exactly the clock, tool_start and tool_next. The
[summary](evidence/async-writer-integration/summary.json) identifies accepted
logs, original Writer red/green evidence, cherry-pick provenance and the
[exact commands](evidence/async-writer-integration/exact-commands.md).
Earlier 466-test logs predate the P2 fix and are retained separately.

The frozen async and original Writer checkout still have their exact recorded
commits/trees and clean status. The new combined graph and guest await final
independent review. No heavy build is running; no publication or Buddy change
has occurred.
