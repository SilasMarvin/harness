# Async WASM code-mode local checkpoint

Historical review: the `OnlyCode` wiring below is superseded by
[wrapper-owned tool composition](../docs/code-mode.md).

This isolated branch starts at PR #1 head
`05d72fa73d7a5bdd7f62367d622b977d44bbf0f0`, whose original main base is
`0aff1301a61cdf52497176ffed2674ccfc1a3a4b`. The synchronous PR and checkout,
original harness checkout, other task worktrees and deployed Buddy are preserved.
This revision has not been published. Its requirements are in
[ASYNC_REQUIREMENTS.md](ASYNC_REQUIREMENTS.md), and the focused core ownership
contract is in [OWNERSHIP_CHECKPOINT.md](OWNERSHIP_CHECKPOINT.md).

The original source API returns `Content = Vec<Box<dyn Block>>` from
`Tool::call(Value, Cx)`. ToolSpec had input schema and no output schema;
ValidateOutput accepted the canonical Content. This spike adds a canonical Json
block, optional output-schema metadata, programmatic and model projections, and
an explicit Serialize adapter. There is no parallel structured-result field.
Text stays text; singleton Json becomes its value; mixed Content stays ordered.
Provider adapters project Json to compact text while journals retain its tag and
value. Existing output validators still receive Content. Draft-7 output checks
validate its programmatic projection. Details and compatibility effects are in
[CANONICAL_CONTENT_REVIEW.md](CANONICAL_CONTENT_REVIEW.md).

## Run locally

```sh
export CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang
./spike/run-async.sh
```

The script uses locked offline resolution and two build jobs. It rebuilds the
separate rquickjs 0.14 guest workspace for wasm32-unknown-unknown, then runs core
ownership, TaskTool and actual guest integration tests. Rust 1.95.0 via the
existing stable alias has the installed WASM target; the 1.95.0 alias does not.
Wasmtime 42 has a Rust 1.91 minimum. The guest artifact and provenance live in
[artifacts/async-manifest.json](artifacts/async-manifest.json). The historical
synchronous artifact remains untouched. Do not use a target directory in parallel
from two checkouts: Cargo reused a stale core artifact until only the harness
packages were cleaned. No dependency cache was cloned.

## Bindings and ownership

Native functions return genuine Promises. A fresh QuickJS runtime executes an
async user function with top-level await. The private helper closure owns
resolvers and output; user source is separately evaluated and only receives the
public tools, callTool, text and image functions. Relevant helper intrinsics are
captured or frozen. Schema declarations return Promise<T> and retain native tool
and nested property descriptions. The declaration renderer remains conservative;
JavaScript is not type-checked.

```js
const [a, b] = await Promise.all([
  tools.structured({kind: 'object'}),
  tools.structured({kind: 'array'})
]);
text(a.value + b.reduce((sum, n) => sum + n, 0));
image(await tools.image({}));
```

The Agent keeps its native registry. Install OnlyCode in both model and tool
middleware; the model sees one code ToolSpec. Host capability names provide an
additional allowlist. Each nested invocation traverses the complete runtime and
agent tool middleware with original Cx, unique invocation id and outer parent id.
It does not acquire the outer semaphore or invent native model journal pairs.
Approval, input schema, custom/output schema checks and recursion guards apply.

The guest has exactly three imports: the clock, tool_start and tool_next. One
execution owns the Store and QuickJS. Native futures retain copied inputs and Cx,
never guest pointers, Caller or JS values. An execution-owned FuturesUnordered
polls independent full-chain calls. Defaults bound pending calls to eight, total
calls to 32, aggregate serialized arguments plus queued completions to 8 MiB,
and Promise jobs to 100,000. Existing heap, stack, linear-memory, fuel, deadline,
source, bridge, diagnostic, output and image limits remain. No WASI, Node,
require, fs, fetch, process or timer capability is installed. Bash remains an
explicit native tool; tests use printf in a temporary directory.

Top-level settlement stops Promise continuations. Pending native calls are
canceled and queued replies discarded with an explicit result notice; there is
no implicit await of floating work. text(Promise) fails. Ordinary native failures
reject their Promise; Cancelled, ShutDown and Journal remain fatal through catch
and allSettled. Completed side effects survive later script failures, while
partial script output is discarded.

TaskTool owns children before spawn middleware can suspend after the terminal.
An opt-in scope reserves bounded ownership, inherits through non-detached
children, and retains repeatable completion results. Cancel/drop signals child
cancellation; normal code-mode cleanup and outer dispatcher abort await durable
child settlement. AgentHandle's detach-on-drop API remains unchanged. TaskTool
now cancels unfinished descendants when its invocation ends and preserves fatal
journal/shutdown errors. Core tests cover cancellation during cleanup and
concurrent cleanup waiters. Finished leases count toward the scope limit.

## Evidence and limitations

[evidence/async-revision](evidence/async-revision) contains separate async logs
and summaries. Earlier 445-test evidence describes the synchronous PR only and
cannot approve this revision. Native and TaskTool overlap are demonstrated by
actual two-party barriers and unique child ids, not timing assumptions. Native
completion order is reversed and Promise.all results retain source order.

The separate Writer checkout contains a focused runtime tracking fix and its
own regression/evidence commits. It is not incorporated into this branch.
No acceptance, push, PR update, merge, Buddy pin or deployment is implied.
Independent review remains a separate gate.

Native allocations and independently detached tasks remain native-tool
responsibility. Cleanup waits for admitted children; an uncooperative child or
Journal can delay settlement indefinitely. Helpers freeze common intrinsics,
which changes scripts that monkey-patch them. Image validation checks strict
base64, supported MIME, size and signatures, not full image decoding. The media
boundary fixture is a signature payload. Native terminal-tool policies such as
exit_on_tool only observe outer calls, so exclude terminal native capabilities
until a consumer defines their semantics. Actual Pi integration, Linux execution,
a production sandbox audit, persistent JS store, discovery and observer/UI
migration are outside this local spike.

## Final local validation

The final source commit `7871aa518fa1d876a2e01a2c9931433e771dc2b6` passes
**462 tests across 49 targets**, with no failures, ignores or filters. Runtime
integration has six unit tests, three concurrency tests and six offline tests,
including 63 main guest cases, two media boundaries, actual runtime shutdown and
real linear-memory pressure. All eight ownership and thirteen TaskTool tests
pass. Strict workspace and guest Clippy, two doc tests, warning-free rustdoc,
workspace/guest formatting, native Rust 1.91 and Linux ARM64 library checks pass.
Runtime execution was on macOS ARM64; Linux was compile-only.

The guest is 1,349,673 bytes, SHA256
`af63cce8ee6fa6b7b96e264c52a29b67ed5c972c2f187aea90fea5d3f2aab12e`.
The [final summary](evidence/async-revision/summary.json) and
[exact commands](evidence/async-revision/exact-commands.md) identify accepted
runs and retained failed attempts. The localhost mocks required a sandbox
allowance; credentials were unset. The rendered declaration evidence is
whitespace-normalized. No heavy build remains running. Independent async and
Writer review, Writer integration, Linux execution and production acceptance
remain open; no publication or Buddy change has occurred.
