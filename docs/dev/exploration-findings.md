# Exploration findings

We build throwaway agents against MiniMax-M2 to check that the library is easy to use and can express the
agents we want, then fix what they turn up. This is a working document: each round lists what broke, what
was missing, and what was awkward, and what we did about it.

The agents live in `examples/playground/src/bin/` (uncommitted). Run one with
`cargo run -q -p playground --bin <name>`; it needs `MINIMAX_API_KEY`.

## Round 1 (2026-09-30): resolved

20 agents (`fanout`, `peers`, `crash_resume`, `pol_*`, `topo_*`, `mw_*`, `life_*`). Every item below is
implemented and tested.

### Bugs

| # | Bug | Fix |
|---|---|---|
| B1 | Two runtimes could write one JSONL file and corrupt it | `JsonlJournal::open` takes an exclusive file lock (`File::try_lock`, so MSRV is now 1.89); `Drop for Harness` stops its agents; `shutdown` releases the journal so it can be reopened |
| B2 | A request to an agent that finished without replying waited forever | `request` fails with `Error::NoReply(id)` when the recipient's inbox owner stops; `Service` answers requests with its turn's final message |
| B3 | Subscribers stayed open after shutdown | `shutdown` closes the event bus once the agents have stopped; each `Events` subscription ends after receiving what was queued for it |
| B4 | `Cache` replayed usage, so `Budget` double-counted | A hit reports zero usage |
| B5 | `Budget` threw away a reply it had paid for | The crossing call returns its reply; later calls are rejected |
| B6 | `Collaborative::exit_on_tool` exited on a failed call | Exits only when that call's result is not an error |
| B7 | OpenAI dropped `reasoning_content` | Mapped to `Thinking` and `Delta::Thinking`, and sent back as `reasoning_content`; signed thinking is rejected loudly, as there is no field for the signature |
| B8 | OpenAI in-stream errors were never retryable | Classified by `code`, then `type` |
| B9 | The model saw `tool error:` prefixes | An `Error::Tool` message is shown bare |
| B10 | Shutdown journaled tool calls as `cancelled` | They read `interrupted` |
| B11 | The turn counter drifted across failed calls and resumes | `Cx::turn` is the number of assistant messages in history; `TurnStarted`/`TurnCompleted` carry the turn attempted |
| B12 | One unregistered custom block made a journal unreadable | `UnknownBlock` round-trips it verbatim; providers reject it loudly |
| B13 | `Cx::for_test` leaked its route | It unregisters when its last clone drops |
| B14 | `AgentSpawned.policy` was always `dyn Policy` | `Policy::name()`, now `Cow<'static, str>` (F10) |

### Surface

| # | Gap | Change |
|---|---|---|
| S1 | Code outside an agent could not receive or request | `Harness::endpoint() -> Endpoint` with `recv`, `send`, `request`, `reply` |
| S2 | Requests to a live recipient could wait forever | `request(to, content, timeout)`, timeout required; `Error::TimedOut` |
| S3 | Late replies entered history as stray messages | Refused; the replier gets `Error::RequestWithdrawn` |
| S4 | A timeout around `join` lost the handle | `join(&mut self)`, cancel-safe and repeatable |
| S5 | A finishing parent left its children running | Sub-agents never outlive their parent (spec updated) |
| S6 | Agents could not carry instructions | `Agent::instructions`, journaled at the head of the seed, not re-applied on resume |
| S7 | Resume could not carry new input | `resume_from` combines with `prompt`/`history` |
| S8 | Usage was in no event | `MessageAppended.usage`, `TurnCompleted.usage` |
| S9 | Telemetry too thin for a UI | Tool input/output on tool events, `ModelAttempt`, `ThinkingDelta` |
| S10 | No model call outside history | `Session::sample`, reported by `SampleCompleted` |
| S11 | No retry middleware | `harness_middleware::Retry` |
| S12 | Unsupported custom blocks failed late | `harness_middleware::LowerBlocks` |
| S13 | Structured output | `harness_policies::StructuredOutput<T>` (after round 2; see R22) |

### Friction

| # | Friction | Change |
|---|---|---|
| F1 | `Service` died on one failed turn; no per-delivery cap | Keeps serving and replies with the error; `max_turns_per_delivery` |
| F2 | Custom policies copied private helpers | `run_until_end_turn`, `next_action`, `Action` exported |
| F3 | No policy error variant | `Error::Policy` |
| F4 | `Error::Closed` meant too many things | Only this agent's own inbox; sends to an agent not accepting are `UnknownAgent` |
| F5 | `BudgetExceeded(String)` | `BudgetExceeded { limit: Limit, max, spent }` |
| F6 | Validators and approvers could not say why | Both return `Result<(), String>`; `Approver` takes `&ToolInvoke` |
| F7 | `SchemaValidation` reported one error, no path | Every violation, each with its JSON Pointer |
| F8 | Missing helpers | `text_of` (moved to core), `Delivery::text`, `Message::new`, `event_type` |
| F9 | Spawning required a seed | An empty seed is allowed |
| F10 | `Policy::name` was `&'static str` | `Cow<'static, str>` |
| F11 | `Compact` dropped silently; `count_tokens` unused | Marker message after the head (outside the count, so a provider's cache of the head still applies); `count_tokens` removed |
| F12–F14 | Docs | `max_depth` example; `ModelParams::extra` follows the agent; inboxes are not journaled (spec) |

### Calls made while implementing

- `Error` is `Clone` (I/O and serde errors are behind `Arc`), so a joined result can be returned again.
- Dropping a `Harness` cancels its agents as shutdown does, without waiting. A temporary
  `Harness::builder().build().spawn(..)` therefore stops its agent at the end of the statement.
- `Service` answers a failed turn's request with the error's text, so a requester cannot tell an error
  from an answer by type. A structured reply would need a reply envelope in core.

## Round 2 (2026-10-01)

17 agents in four groups (`r2_msg_*`, `r2_pol_*`, `r2_mw_*`, `r2_dur_*`), live on MiniMax-M2 except
scripted repros. Every round-1 change held up live. No crash point or kill method corrupted a journal.

### Fixed

| # | Finding | Change |
|---|---|---|
| R1 | `Service` never answered its seed or a resume's new input; the next delivery was answered together with it | `Service` answers a trailing user message before serving deliveries |
| R2 | Dropping an `AgentHandle` closed the inbox, so `spawn(..).execute().await?.address()` gave an unreachable live agent (hit by two explorers and by me) | Dropping a handle leaves the agent running and reachable; `close()` is explicit; `detach()` removed |
| R3 | Concurrent `Session::sample` calls shared one attempt counter, so `ModelAttempt` numbering and delta discarding broke | Each model call has its own id and attempt count (`Cx::call_id`); `TurnStarted`, `ModelAttempt`, `TextDelta`, `ThinkingDelta`, `TurnCompleted`, `SampleCompleted` carry `call` |
| R4 | `Budget::tokens_spent` stayed 0 without `max_tokens` | Always counts |
| R5 | `TurnLimit::new` said "model calls" | Says completed turns, and that samples are bounded by `max_tokens` |
| R6 | `shutdown` doc promised to release a journal the caller still held | Doc says it drops the runtime's reference; the lock error says "still open, in this process or another" |
| R7 | After `drop(Harness)` the lock lasted until every `Arc` to the runtime was gone (2 s with a `Cx` on a blocking thread) | The runtime releases the journal as soon as its agent tasks stop |
| R8 | A model middleware that awaits without watching the cancel token hung cancel and shutdown | `Session` races the model chain against the agent's cancel token |
| R9 | `Chat` resumed with no input after finishing sent its own answer back as a prefill and answered twice; with no history it called the model with nothing | It returns the answer already in history; an empty history fails with `Error::Policy` |
| R10 | `.history(h).prompt(p)` silently dropped `h` | `prompt` and `history` append to the seed |
| R11 | Committing a sample journaled no usage | `Session::commit(&Outcome)`; `push` takes `impl Into<Arc<Message>>` |
| R12 | `Service` error replies looked like answers | `Cx::reply_error` / `Endpoint::reply_error`; the request fails with `Error::ErrorReply(message)` |
| R13 | A tool could not start background work that outlives its agent | `SpawnBuilder::detached()`: keeps its lineage, runs under the runtime (spec updated) |
| R14 | Sub-agents could not be traced to the tool call that spawned them | `Cx::tool_use_id()` in a tool call; `AgentSpawned.tool_use` |
| R15 | A failed attempt left no trace for observers | `ModelAttemptFailed { call, attempt, error }`; `ModelAttempt.model` names the model requested |
| R16 | A journal could not list its agents | `Journal::agents()` (default fails loudly; JSONL, memory, and no-op journals implement it) |
| R17 | `OutputValidator` was sync and saw only the tool name | `async fn validate(&ToolInvoke, &Content)`, matching `Approver` |
| R18 | `LowerBlocks` could not be applied to one branch of a fallback | `LowerBlocks::apply(&mut Request)` |
| R19 | Default policy names were full type paths, journaled | Module paths are stripped: `Logged<Chat>` |
| R20 | `ToolCallCompleted` had no tool name | Added `name` |
| R21 | Fallback ordering and `ModelParams::model` undocumented | `Retry` doc says a fallback goes outside it; `model` follows the agent, like `extra` |
| R22 | Requests the requester gave up on were still served, so a pool retrying on `TimedOut` duplicated work | `Delivery::withdrawn()`: a token cancelled once the requester stops waiting; `Service` skips a request withdrawn before its turn (it does not abort a turn midway, which could leave tool uses unanswered) |
| R23 | Getting validated JSON out took a submit tool or ~50 lines of policy | `StructuredOutput<T>`: runs like `Chat`; a final reply that does not parse as `T` or fails `check` stays in history, is answered with the reason, and the agent continues, up to `max_attempts`; `StructuredOutput::<T>::parse` reads the value from the result. Verified live: MiniMax gave 5 days for a 3-day check, then corrected itself |

### Review pass

Three reviewers read the whole change against the spec. Fixed:

- **Resume ordering.** An agent unregistered its id before journaling `AgentFinished`, so a resume
  right after a `NoReply` could journal its `AgentSpawned` first. It now closes its inbox, journals
  `AgentFinished`, then unregisters.
- **Finishing cancelled the agent itself**, not just its children, so a `Cx` kept by a background task
  reported `Cancelled` for an agent that finished normally. Sub-agents now hang off a separate
  children scope.
- **Shutdown could still journal `cancelled`** when a tool returned `Error::Cancelled` itself before
  the abort; such results now read `interrupted` too.
- **A reply already delivered could lose to a cancel**; the reply now wins.
- **Writes after shutdown went to a no-op journal**; they now fail with `ShutDown`.
- **Dropping `push`/`call`/`commit`/`dispatch` mid-write** left the journal ahead of the history.
  Every later append now fails loudly; the cancel-safety is documented on `Session`.
- **Resume could not tell a finished answer from a cut-short one.** `MessageAppended` journals the
  stop reason, `Session::last_stop()` exposes it, and `harness_policies::answered` reads it: `Chat`,
  `StructuredOutput`, and `Collaborative` return a finished answer, fail a cut-short one again, and
  continue a paused one or a prefill.
- **`Service`** served a seed only if it ended in a user message (missed one cut off mid-tool),
  returned a failed seed turn as success, and decided what to serve past with a denylist. It now
  serves any unanswered seed and fails if that turn fails, returns its last successful turn, and
  allowlists the errors it serves past.
- **`Collaborative`** called the model with an empty history (now waits for a delivery) and checked
  the stop reason before a successful exit tool (now exits first). **`next_action`** treated a
  `ToolUse` stop with no tool uses as `Continue` (now fails).
- **JSONL streams kept the file locked**; they now hold the journal weakly.
- **`deserialize_content` was private**, so custom blocks holding content could not read unknown
  nested blocks; it is exported, used by `ToolCallCompleted`, and its errors name the block.
- Smaller: `TaskTool` passes `ShutDown` through; a tool panic reads `tool panicked: ...`; finished
  inboxes drop queued signals; `short_type_name` keeps `<T as Tr>::Assoc`; OpenAI classifies
  in-stream invalid-request and auth errors and truncates them; `StructuredOutput` accepts a
  one-line fence and words its feedback cleanly.

API corrections:

- Model-call telemetry is one lifecycle: `ModelCallStarted { call, turn: Option }`, then
  `ModelAttempt`/`ModelAttemptFailed` per attempt, then `ModelCallCompleted` or `ModelCallFailed`
  (cancel included). It replaces `TurnStarted`, `TurnCompleted`, and `SampleCompleted`; a sample is
  a call with `turn: None`.
- `ToolCallRequested`/`ToolCallCompleted` name the tool use `tool_use`, not `id`;
  `Cx::call_id` is `Cx::model_call_id`.
- `SpawnBuilder::detached` exists only for `Cx` and `resume_from` only for `Harness`, checked by the
  compiler; the spawner takes an opaque `PendingSpawn`, so `execute` is the only way to spawn.
- `Delivery::is_withdrawn()` and `async Delivery::withdrawn()` replace the exposed token.
- `harness_core::text` is `text_content`; `Journal::agents` is required; `Retry::new()` takes its
  attempt count through `max_attempts`.

Declined: dropping `Harness::send` in favour of `Endpoint` (it is the simple path for `main`);
replies across two `Harness`es (outside the single-runtime scope); an attempt number on deltas
(only matters for hedged requests, which nothing does); a completion event for `commit` (the
sample's `ModelCallCompleted` already reported the call, and `MessageAppended` journals its usage).
On Windows, a JSONL journal's `load` reads through a second handle, which the mandatory lock
would block; the lock is advisory on Unix, where this is tested.

### Open

These need a decision or more evidence. Recommendations first.

- **Wrapping policies cannot act after the inner policy returns**, because `Policy::run` takes the
  `Session` by value. Changing it to `&mut Session` is a breaking change to the central trait; the
  only use so far is a wrapper adding a final turn. Recommend waiting for a second use.
- **Failed attempts' usage is lost.** Providers report usage only on success; a stream cut after
  1,144 bytes of thinking was billed but never counted. Needs `ProviderError.usage` filled by
  providers that know it. Recommend doing it with the next provider pass.
- **`Stop` cannot say "parent finished"**, and there is no cancel by id. Both small; do them if a
  supervisor UI needs them.
- **`Service` drops `Delivery::from`**, so a subscriber in a group chat cannot tell who spoke.
  Proposal: an optional formatter on `Service`.
- **Smaller:** `Delta::ToolInput` for streaming tool arguments; a provider label on `ModelAttempt`;
  a way to close out an orphaned sub-agent without running it.

### Kept as is

- One complete non-JSON line makes a JSONL journal unopenable. Corruption should be loud; a repair
  tool can come later.
- `Event::as_any` returns `&dyn Any`, which is not `Send`; downcast before awaiting.
- Extensions are fixed at `build()`.
- Anthropic hoists every system message into the system prompt while OpenAI keeps it in place;
  documented on the providers.

### Not library issues

- MiniMax ignores `ToolChoice::Named` on both endpoints, and drops prior-turn reasoning server-side
  whatever field it is sent in.
- Suspected, unverified: the Anthropic provider sends unsigned `Thinking`, which the real Anthropic
  API may reject with a 400 (loud either way); and a power loss could persist `AgentSpawned`
  without the instructions journaled in the same append.

## Round 3 (2026-10-12)

45 agents in eight themes, live on MiniMax-M2 except scripted repros: code mode (`r3_code_*`),
durability and resume (`r3_dur_*`), messaging topologies (`r3_msg_*`), middleware and
observability (`r3_mw_*`), a newcomer working from the docs alone (`r3_new_*`), custom policies
(`r3_pol_*`), emergent multi-agent systems (`r3_wild_*`) and realistic work agents
(`r3_work_*`). No crash or kill corrupted a journal. The costliest findings were instructions
read as input (six of eight themes hit it), code mode's first programs failing on harness
ergonomics before doing any work, and recovery after a crash, which the docs did not describe.

### Changed

| Finding | Change | PR |
|---|---|---|
| `Service` and `Collaborative` read an instructions-only history as input and called the model with a lone system message, which Anthropic-compatible APIs reject, so every resume died too; `Chat` called the model instead of asking for a prompt | `harness_policies::seed` classifies a history once into `Seed`; only system messages is `Nothing`; `answered` removed | #13 |
| A resumed `Service` failed on the restored input's turn, and failed every later resume the same way | `Session::restored()`; `Service` serves restored input and serves past its failure | #13 |
| Policies re-derived which results answer an outcome | `Session::results(&Outcome)` | #13 |
| Adding to each request meant copying the turn loop | `run_until_end_turn(session, shape)` shapes each request | #13 |
| `StructuredOutput` never told the model the shape | `new()` sends `T`'s schema with each request, not journaled; `described_by_prompt()` for a `T` without one | #13 |
| Agents hit `TurnLimit` mid-task without warning | `TurnLimit::warn_within` | #13 |
| `tools.f()` without arguments failed | Passes `{}`; such a parameter is optional in the declaration | #15 |
| The model did not know a run's limits | Limits in the description; every refusal names its number | #15 |
| `Promise.all` over a write tool applied eight writes, then failed | Calls past `max_pending` or `pending_bytes` wait and start in order; `max_calls` stays a hard limit | #15 |
| A tool's rejection had no program stack | Built in `callTool`: `tools.<name> failed: …`, `error.tool` | #15 |
| A returned `NativeImage` reached the model as base64 text | A top-level one is an image; one nested in the value fails with "use image()" | #15 |
| `const tools = …` clashed with the global; first-line columns were off | Body wrapped in a block; columns corrected | #15 |
| A thrown non-`Error` was described with `String()` | Described as JSON | #15 |
| Nested tools called as top-level tools (6 of 7 logs); enum variant docs dropped | Sections titled `tools.<name>`; union member descriptions rendered, tag first | #15 |
| Duplicate tool names and non-object inputs were accepted | `ToolSet::new` returns a `Result` (`Error::InvalidTools`); `harness_core::Empty` | #14 |
| `impl Tool` without `#[async_trait]` failed with an opaque E0195 | `Tool::call` is a plain `async fn`; no attribute | #14 |
| `?` on a foreign error in a tool | `ToolError::message` takes any `Display`: `.map_err(ToolError::message)?` | #14 |
| Images from bytes needed hand-written sniffing | `Image::from_bytes`, moved from code mode | #14 |
| Three ways to render content as text | `render_text`: each block's `Block::render_text`, one per line, blocks without one left out; `Message::text` uses it | #14 |
| `unknown tool: x` gave no hint | It lists the tools the call could have named | #14 |
| `TaskTool` was always `task`, dropped JSON replies, and lost a failed worker's reply | `TaskTool::new(name, description, agent)`; `render_text`; recoverable `sub_agent_failed` JSON | #14 |
| `edit` took `path`, its siblings `file_path` | `file_path` | #14 |
| Two runtimes could run one agent from one SQLite file | A per-agent lock; `agents()` is one query | #16 |
| A spawn rejected by middleware consumed its mailbox | `SpawnBuilder::inbox(&Mailbox)`, retryable | #16 |
| `project` ignored context checkpoints | `history` (checkpoint-aware) and `transcript` | #16 |
| Agents had no readable label in the journal | `Agent::name`, `Cx::agent_name` | #16 |
| `Custom` looked durable and was not | A `CustomEvent` type, sent with `Cx::emit` or journaled with `Cx::record`, read back with `Record::custom`; `Event` is sealed | #16 |
| A phased policy could not narrow its tools | `dispatch` runs only the tools the policy's request offered | #16 |
| A lagging observer lost an `AgentSpawned` | Telemetry is dropped first | #16 |
| Sends queued at finish vanished silently; a request to self hung | `DeliveryDropped`, `Session::discard`; `Error::RequestToSelf` | #16 |
| A replacement ending in unanswered tool calls blamed the policy | Reported as an invalid checkpoint | #16 |
| The model read `interrupted` as done | "interrupted: the process stopped while this call ran; it may or may not have taken effect" | #16 |
| `&handle.address()` inside `join!` failed with E0716 | `AgentHandle::address` returns `&Address` | #16 |
| No README, crate example or crash-recovery guide; architecture.md showed three chains | Root README, `harness_core` example, three examples, crash recovery, rewinds, `Service`, `Harness`, `Cache` and `reply_error` caveats, code mode's build profile | #17 |

### API simplification

A later pass removed every second way to do the same thing, editing the open PRs in place:

- P1 (#13): one `run_until_end_turn(session, shape)`.
- P2 (#15): `CodeToolBuilder::tool(Arc<dyn DynTool>)` is the only way to add a code tool's tools.
- P3 (#14): `tool_fn` and `FnTool` removed; a typed tool is an `impl Tool`.
- P4 (#14): `ResultExt` removed; `ToolError::message` takes any `Display`.
- P5 (#14): `input_schema_for` and `output_schema_for`, named by direction; `schema_for` removed.
- P6 (#14): one text rule, `render_text`, which `Message::text` and `Delivery::text` use;
  `text_of` removed.
- P7 (#16): custom events are `CustomEvent` types sent with `Cx::emit` or `Cx::record` as one
  `Custom` event; `Event` is sealed; `Session::discard`.
- P8 (#16): the policy's request binds which tools `dispatch` runs; `Session::offer` removed.

Phase 2 follows as new PRs stacked on #17: one event subscription, messaging by `AgentId` with
synchronous sends, one error per job in the tool crates, and one name and one path for each
remaining concept.

### Design rounds

These need a design before code:

- Resolving interrupted calls on resume: a per-tool hook on `DynTool`, with `TaskTool` resolving
  through its child.
- A lossless stream scoped to one run.
- A rewind primitive with stable marks.
- Request cycles between agents.
- `Session::records()`, so a policy reads its durable records on resume.
- A typed `ErrorReply`.
- A `Stop` for a finished parent.
- Whether a resume should fail on, or apply, changed instructions or name.

### Declined

`BashTool` environment default; `layer_*_inner` (a spawn middleware places a layer innermost);
narrowing the code tool's nesting ban, or `Vm::eval`; `harness.chat()` (the `service-chat` example
covers it); `Retry` on by default (providers document that they never retry); a messaging toolkit
and `Delivery::from_name` (no consumer); grep, glob, path confinement and stale-write tools;
per-agent and restart-surviving budgets; `Harness::record`; journal migration helpers;
`SampleLimit`; `Provider::name`; sample bodies on `ModelCallCompleted`; `commit` refusing a stale
sample (documented instead); a fresh context per `Service` delivery; spawn middleware seeing
`Agent` fields, and lifetime guards.
