# Context checkpoints

An agent's history grows with every message. A context checkpoint replaces it with a shorter one, durably, so the model keeps seeing the shorter history after a restart. The journal still keeps every original record; a checkpoint changes what is replayed, not what is stored. A journal may offer to remove the records a checkpoint supersedes, as the SQLite journal's [`remove_superseded`](../crates/harness-journal-sqlite/src/lib.rs) does.

## Mechanism

`Session::checkpoint_context(replacement)` journals a `ContextCheckpoint` event holding the new history, then adopts it. A resume whose agent's instructions differ from the restored history's leading system message journals one too, without the signed reasoning. Resuming an agent replays from its newest checkpoint: the checkpoint's messages, then every message appended after it. `Journal::load_resume` supplies those records. Its default reads the agent's full stream and drops what precedes the newest checkpoint; a backend can override it to skip that work, as the SQLite and PostgreSQL journals do with an index.

Core checks only that the replacement is structurally valid; `Session::checkpoint_context` lists the checks. What to keep is the caller's decision. Core does not require keeping system messages or the latest request; `Summarize`, below, keeps system messages and the most recent messages.

A replacement that changes a message, or leaves out one that others follow, takes the signed reasoning out of the messages after it with `without_bound_thinking`. Its signature covers everything the model had read before it, and a provider that checks this refuses every later request. Cutting the history off at some point, or appending to it, changes nothing before what is kept.

A checkpoint is a self-contained snapshot: it holds every message it keeps, so a resume needs nothing before it, and records before it are never read again. The cost is that each checkpoint writes the whole kept history again, images included, and the journal keeps the superseded copies until they are removed. Layers should therefore change the history rarely, in steps, rather than a little on every request.

The turn counter, `Cx::turn`, counts assistant messages over the agent's life. A checkpoint does not reset it, and a resume restores it from the checkpoint. A checkpoint also keeps whether the agent's latest work ended in an interrupt (`Session::is_interrupted`).

A checkpoint is written before it is adopted. If the write fails, the session refuses further journaling and sampling: the checkpoint may or may not have committed, so only the journal knows the true history. Resume the agent to continue. Dropping the future mid-write does not stop the write, and the checkpoint takes effect when it ends.

A checkpoint replaces the history that `Session::history` shows. If something was appended since, such as an interrupt's note that a wait on the agent's `Cx` reported, `checkpoint_context` fails with `Error::StaleCheckpoint` and changes nothing, and the session then shows the newer history. Compute the replacement again from that.

## Context middleware

Compaction belongs in context middleware, not in each policy. `Session::build_request`, the only way to build a request for the history, first runs the agent's `ContextUpdate` middleware chain over the history, checkpoints the result if it differs, and then builds the request from the new history. So every policy that builds requests gets compaction, and none can skip it by accident. Layers are installed with `HarnessBuilder::layer_context` or `Agent::layer_context`; runtime layers run outside agent layers, as for every other chain.

`build_request` is async and may call a model, and dropping it, as a timeout or a race does, loses that work. Await it on its own, and pass the request it returns to `step`.

`sample` and `step` take whatever request they're given and never run context middleware. A policy that hand-builds a request, such as a summarizer's own prompt, bypasses compaction deliberately.

## Content the model refuses

A message too long for the model, or a file it cannot read, makes the model refuse every request that holds it, so a conversation fails at each turn from then on. A context layer runs before the call and does not see the refusal, and a model layer changes one request and not the history. So the policy recovers: `harness_policies::leave_out_refused` puts a notice in the place of what was likely refused, as a checkpoint, and the policy calls the model again. The reference policies do so under `OnRefused::LeaveOut`, and a policy of a program's own can call it after a refusal. Its [rustdoc](../crates/harness-policies/src/refused.rs) says what goes first.

It needs no state of its own. A process that stops between the refusal and the checkpoint leaves the history as it was, and the resumed agent is refused again and recovers then. It leaves out only what the user and the tools put in, so a history too long with the model's own messages needs a summary.

## Rewinding from a policy

A policy may call `checkpoint_context` itself, for example to rewind: to drop a failed attempt and continue from an earlier point. The same checks apply, and one of them shapes a rewind: when the history ends in a model reply, the replacement must also end in an assistant message, so a rewind cannot cut a final reply off. `Session::checkpoint_context` shows the pattern: append the message that should follow the rewind, then checkpoint the kept prefix followed by that message.

Each rewind journals the whole kept prefix again, and the message appended before it stays in the journal's transcript. An index into the history taken before a `build_request` may be stale, since `build_request` may checkpoint; find the point to rewind to by its message (`Arc::ptr_eq`) instead.

## Summarize

`harness_middleware::Summarize` is the reference context middleware: once the history reaches a token trigger, it replaces everything but system messages and the most recent messages with one model-written summary, which the next summary rolls forward. Its [rustdoc](../crates/harness-middleware/src/summarize.rs) says how it sizes the history, what it keeps, and how its summarizer agent is journaled; the [`service-chat`](../examples/service-chat) example installs it. Applications with other needs write their own context middleware; core accepts any structurally valid replacement.
