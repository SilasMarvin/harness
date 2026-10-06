# Async code-mode revision: requirements checkpoint

Historical checkpoint: the `OnlyCode` wiring described below is superseded by
[wrapper-owned tool composition](../docs/code-mode.md). Its async execution and
ownership requirements remain applicable.

Status: local implementation and validation are complete. The final workspace
run passes 462 tests across 49 targets, plus strict lint/docs/format checks and
MSRV/Linux library compile checks. Evidence is separate from the synchronous PR.
Independent review is pending; no publication is authorized.

Base: PR #1 head `05d72fa73d7a5bdd7f62367d622b977d44bbf0f0`, isolated branch
`spike/pi-async-codemode`. Behavioral reference: official Pi commit
`28dcce2ba45ce4a9efeb0f5b686f0be830fd89b9`, specifically codemode's worker,
prelude and host, plus the comparison report in task-6. PR #1 stays unchanged.

## Actual problem

The existing WASM guest synchronously awaits one native call in a host import.
It rejects returned Promises and does not pump queued jobs. Consequently it
cannot overlap native calls or TaskTool sub-agents, and unreturned async
continuations can disappear. The user source shares lexical scope with private
helper state and can patch shared intrinsics to corrupt output serialization.
The declaration renderer omits native tool and property descriptions when
OnlyCode hides the original native ToolSpecs.

TaskTool awaits an AgentHandle, whose documented Drop deliberately detaches.
Dropping a bridge future therefore needs explicit cancellation ownership. A
guard acquired only after SpawnBuilder::execute returns has a race: middleware
can await after the spawn terminal has created a child but before returning its
handle. Ownership must attach at the terminal before that handle can be lost.

## Required behavior

- Every native function and callTool returns a real Promise. Top-level await,
  chaining, Promise.all and Promise.allSettled work. Independent native and
  TaskTool calls overlap, demonstrated by barriers rather than timing guesses.
- Native calls keep the original Cx identity, runtime and agent middleware,
  extensions and cancellation. Each gets a unique invocation id and the outer
  code id as parent. They do not acquire the outer dispatch semaphore or create
  synthetic model-issued tool-use/result journal pairs.
- Canonical Content remains the sole result path. Json is directly available as
  an object/array/null; Text remains a string; images require explicit image().
  Existing validation, approvals, output checks, capability checks and recursion
  guards remain effective for every async call.
- One execution owns the Store and QuickJS state. Native futures own copied
  names, arguments and Cx only, never Caller, guest memory or JS values. Bound
  total calls, active/pending calls, queued completions and their aggregate bytes.
- Top-level settlement cancels outstanding calls; it never implicitly awaits
  floating calls. Report canceled work explicitly. Completed effects survive
  later errors. Stop guest continuations after settlement, including output from
  unreturned async work. Reject text(Promise) rather than emitting `{}`.
- Ordinary errors reject their Promise and are catchable. Cancelled, ShutDown
  and Journal errors remain fatal even with catch/allSettled. Deadline, fuel,
  microtask loops, stalled promises and host cancellation all terminate owned
  execution work. TaskTool children cancel and settle; runtime shutdown retains
  its distinct cause. Dropping an execution synchronously signals child cancel.
- User source is evaluated separately from a closure owning helpers/resolvers.
  Capture or protect every helper intrinsic involved in calls, bounds and
  serialization; prototype/global mutation cannot alter emitted host envelopes.
  Tool and nested property descriptions survive declaration generation.

## Minimal solution

Use two narrow tool imports: start a call, then await the next completion. An
execution-owned FuturesUnordered polls independent full-chain invocations. The
guest pumps QuickJS jobs and settles private Promise resolvers by call id. Only
one completion is serialized at a time into a bounded host buffer, with an
explicit aggregate bound on retained call arguments and completion bytes.

Add an opt-in core ownership scope carried in invocation extensions. The spawn
terminal reserves bounded ownership before awaits, registers a child lease
before returning the handle, and propagates ownership to descendants. A lease
cancels on Drop and can wait for the child's finished task. Code-mode cancels
and drains leases on normal/error/deadline paths; TaskTool also holds a local
cancel-on-drop lease. AgentHandle's existing detach-on-drop behavior is retained.
The outer dispatcher retains the registered ownership scopes and waits for them
after aborting a tool future; a Drop guard alone cannot await child settlement.
No generic terminal-tool framework is introduced.

Evaluate an async user function separately from the helper factory. Pass only
public tools/callTool/text/image bindings. Keep private state inaccessible and
protect the relevant intrinsics before user evaluation. Schema declarations
return Promise<T> and carry sanitized tool/property documentation.

## Acceptance matrix

| Area | Required offline evidence |
| --- | --- |
| Async behavior | await, chains, all, allSettled; out-of-order replies mapped by id; native two-party barrier; genuine TaskTool two-party barrier |
| Middleware | schema rejection, approval denial, output rejection, missing/hidden tool, normal errors; runtime+agent layers and original Cx/id/parent assertions |
| Canonical output | object, array, null, JSON-looking Text, empty/mixed Content, explicit native image, printf-only Bash in a temp directory |
| Ownership | floating calls canceled without implicit await; side effects completed before error remain; active work returns to zero; TaskTool child finish awaited; spawn middleware paused after terminal then canceled; descendant cleanup |
| Fatal paths | Cancelled/ShutDown/Journal through catch and allSettled remain fatal; real runtime shutdown during host await; cancellation during host await and single-worker CPU work |
| Bounds | pending and total counts; active/queued/aggregate argument and completion bytes; large native error; output/image limits; stalled Promise; infinite microtask chain; fuel/deadline interruption |
| Isolation | private helper names inaccessible; JSON.stringify/prototype/Promise mutation cannot forge output; text(Promise) fails; missing Node/require/fs/fetch/process/timers; recursion through wrappers/aliases |
| Guidance | native descriptions and nested property descriptions visible in generated Promise declarations |

Existing exit_on_tool consumer policies only see outer calls. Their native
terminal-tool semantics are unsupported here; exclude such capabilities until
the consumer defines behavior. No Pi store, discovery, observer/UI migration,
persistent JS state, live model calls or production changes are included.

Independent review must examine the actual revised source and rebuilt artifact;
the previous synchronous review and test counts cannot approve this revision.
