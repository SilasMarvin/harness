# Context checkpoints

An agent's history grows with every message. A context checkpoint replaces it with a shorter one, durably, so the model keeps seeing the shorter history after a restart. The journal still keeps every original record; a checkpoint changes what is replayed, not what is stored.

## Mechanism

`Session::checkpoint_context(replacement)` journals a `ContextCheckpoint` event holding the new history, then adopts it. Resuming an agent replays from its newest checkpoint: the checkpoint's messages, then every message appended after it. `Journal::load_resume` supplies those records. Its default reads the agent's full stream and drops what precedes the newest checkpoint; a backend can override it to skip that work, as the SQLite journal does with an index.

Core checks only that the replacement is structurally valid:

- every tool use in it is answered, by results that follow it;
- a non-empty history is not replaced with an empty one;
- if the history ends in a model reply, the replacement still ends in an assistant message;
- it holds no more assistant messages than the agent has had turns.

What to keep is the caller's decision. Core does not require keeping system messages or the latest request; `Summarize`, below, keeps system messages and the most recent messages.

A checkpoint is a self-contained snapshot: it holds every message it keeps, so a resume needs nothing before it, and records before it are never read again. The cost is that each checkpoint writes the whole kept history again, images included. Layers should therefore change the history rarely, in steps, rather than a little on every request.

The turn counter, `Cx::turn`, counts assistant messages over the agent's life. A checkpoint does not reset it, and a resume restores it from the checkpoint.

A checkpoint is written before it is adopted. If the write fails, or its future is dropped mid-write, the session refuses further journaling and sampling: the checkpoint may or may not have committed, so only the journal knows the true history. Resume the agent to continue.

## Context middleware

Policies don't call `checkpoint_context` themselves. `Session::build_request`, the only way to build a request for the history, first runs the agent's `ContextUpdate` middleware chain over the history, checkpoints the result if it differs, and then builds the request from the new history. So every policy that builds requests gets compaction, and none can skip it by accident. Layers are installed with `HarnessBuilder::layer_context` or `Agent::layer_context`; runtime layers run outside agent layers, as for every other chain.

`build_request` is async and may write a checkpoint, so call it outside any timeout or race; dropping it mid-write poisons the session:

```rust,ignore
let request = session.build_request().await?;
let outcome = session.step(request).await?;
```

`sample` and `step` take whatever request they're given and never run context middleware. A policy that hand-builds a request, such as a summarizer's own prompt, bypasses compaction deliberately.

## Summarize

`Summarize` is the reference context middleware: compaction by summary. Once the history reaches its trigger, it replaces everything except system messages and the most recent messages with one model-written summary. The previous summary is part of what the next one summarizes, so the summary rolls forward.

```rust,ignore
let agent = agent.layer_context(Arc::new(Summarize::new(summary_provider, 100_000)));
```

**Sizing the history.** The session keeps the latest reply (`Session::last_reply`) with the usage of the call that produced it. When that call's request held the whole history, the usage is the provider's own count of it, and `LastReply::measures_context` says so. `Summarize` then sizes the history as that count plus an estimate of the messages after the reply. Otherwise, as after a checkpoint or a resume, or when a policy sent a request without part of the history, it estimates the whole history. The provider's count includes whatever the request added to the history, such as a system prompt, retrieved context or tool schemas: it is the size the model receives.

**The estimate** (`estimate_tokens`) is the characters of each message's content divided by four, with each image counted as 1,200 tokens. It counts text, thinking, tool names and arguments, and tool results, but not message structure.

For applications with a serialized-text budget, `estimate_text_tokens` instead counts the UTF-8 bytes of serialized message JSON, rounded up per four bytes. It includes system messages and JSON framing, replacing native images (also inside nested tool results) with omission markers. It excludes image token costs, provider framing, tool schemas, model parameters, and later request enrichment. These two estimators serve different budgets and are not interchangeable.

**What it keeps.** The most recent messages adding up to at least `keep_recent_tokens` by estimate (20,000 by default), extended back so they never start with tool results. They don't reach back to the latest user message: in one long turn, the request itself and the early tool calls are summarized, and the summarizer is told to state the request in full and what has been done so far.

Use `keep_recent_messages(count)` to keep at least that many messages and the complete latest user-message suffix, extending back over tool results. It replaces token-based retention; both modes preserve every system message in order and keep retained messages unchanged. If an application's active request spans later user-role correction messages, pass the full active suffix count. A zero trigger lets the application's own budget policy decide when to invoke compaction:

```rust,ignore
let summary = Summarize::new(summary_provider, 0)
    .keep_recent_messages(active_messages.max(recent_messages))
    .params(ModelParams { max_tokens: Some(32_768), ..Default::default() });
```

An empty eligible prefix, or one containing only the previous summary, needs no model call. Summary-only prefixes using the older provenance label are also reused when their agent id matches, including after resume.

The summary is written by a short-lived child agent that samples once, with no tools and a request it builds itself, so context middleware never runs for it and it never recurses. Runtime model middleware applies to it; the parent agent's own model layers do not, so use `Summarize::layer_model` to add any. Native images in the source become text placeholders, since the summarizer reads the source as text. Any failure, including a timeout or an oversized source or summary, fails the request and leaves the history unchanged.

The default output budget is 2,048 tokens; an explicit positive `ModelParams::max_tokens` is preserved without a hidden clamp, and zero is an error before sampling. A completed assistant response must contain nonempty text within the configured byte bound. Separate `Thinking` and `RedactedThinking` blocks are accepted but excluded from the stored summary and child result; other block types and incomplete stops remain errors.

Because the summarizer is an agent, its spawn and finish records appear in the journal under its own id. A consumer that projects one agent's conversation should filter by agent id.

Applications with other needs write their own context middleware; core accepts any structurally valid replacement.
