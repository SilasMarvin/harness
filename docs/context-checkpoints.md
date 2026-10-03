# Context checkpoints

An agent's history grows with every message. A context checkpoint replaces it with a shorter one, durably, so the model keeps seeing the shorter history after a restart. The journal still keeps every original record; a checkpoint changes what is replayed, not what is stored.

## Mechanism

`Session::checkpoint_context(replacement)` journals a `ContextCheckpoint` event holding the new history, then adopts it. Resuming an agent replays from its newest checkpoint: the checkpoint's messages, then every message appended after it. `Journal::load_resume` supplies those records. Its default reads the agent's full stream and drops what precedes the newest checkpoint; a backend can override it to skip that work, as the SQLite journal does with an index.

Core checks only that the replacement is structurally valid:

- every tool use in it is answered, by results that follow it;
- a non-empty history is not replaced with an empty one;
- if the history ends in a model reply, the replacement still ends in an assistant message;
- it holds no more assistant messages than the agent has had turns.

What to keep is the caller's decision. Core does not require keeping system messages or the latest request; the reference middleware below does.

The turn counter, `Cx::turn`, counts assistant messages over the agent's life. A checkpoint does not reset it, and a resume restores it from the checkpoint.

A checkpoint is written before it is adopted. If the write fails, or its future is dropped mid-write, the session refuses further journaling and sampling: the checkpoint may or may not have committed, so only the journal knows the true history. Resume the agent to continue.

## Context middleware

Policies don't usually call `checkpoint_context` directly. `Session::prepare_request` runs the agent's `ContextUpdate` middleware chain over the history, checkpoints the result if it differs, and returns the request for the new history. Layers are installed with `HarnessBuilder::layer_context` or `Agent::layer_context`; runtime layers run outside agent layers, as for every other chain.

The reference policies call `prepare_request` before each model step. A custom policy should too, outside any timeout or race, since dropping it mid-write poisons the session:

```rust,ignore
let request = session.prepare_request().await?;
let outcome = session.step(request).await?;
```

`build_request` and `sample` never run context middleware.

## Reference middleware

`Compact` installed with `layer_context` drops older messages until at most `max_messages` remain, replacing each dropped run with a `[N earlier messages omitted]` marker. It always keeps the leading system messages and first message (normally the task), every other system message, the latest user message and the most recent unit, so it bounds a long tool loop under a single prompt. `max_bytes` adds a soft target on the history's serialized size. Installed with `layer_model` instead, `Compact` rewrites only each request, as before.

`Summarize` replaces older messages with a model-written summary. It keeps every system message, and verbatim at least the last `keep_recent` messages, extended back to the latest user message. Everything before that becomes the source for one summary, including any earlier summary. Set `trigger_estimated_tokens` so it summarizes only once the history is large; without it, any message that ages out triggers a new summary before the next model call.

The summary is written by a short-lived child agent that samples once, with no tools and without running context middleware, so it never recurses. Runtime model middleware applies to it; the parent agent's own model layers do not, so use `Summarize::layer_model` to add any. Native images in the source become text markers, since the summarizer reads the source as text. Any failure, including a timeout or an oversized input or summary, fails the step and leaves the history unchanged.

Because the summarizer is an agent, its events appear in the journal under its own id. A consumer that projects one agent's conversation should filter by agent id.
