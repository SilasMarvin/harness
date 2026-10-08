# Context checkpoints

`Session::checkpoint_context(Vec<Arc<Message>>)` explicitly replaces model context between completed tool cycles. The runtime creates a version-1 `ContextCheckpoint` with its agent id, original lineage, lifetime assistant-message counter, last stop reason and replacement messages. Its journal sequence is the boundary it covers. `Cx::record` rejects this core-owned event.

Both old and replacement contexts must have closed, correctly paired tool calls/results. Every system message retains its exact content and relative order; the leading system prefix stays at the front. The newest user message and everything after it remain unchanged. Without a user message, the last message and its complete tool-result group remain unchanged. Earlier ordinary conversation can be replaced by caller-supplied context. Validation failures happen before writing and do not poison the session.

The per-agent ordered writer commits the event before the session adopts or publishes the replacement. A dropped write future or returned journal error poisons the session: its outcome may be uncertain. Further append, sample, dispatch or checkpoint operations fail until the agent is resumed from its journal. This does not roll back a committed write. `NoopJournal` still provides no restart durability.

`Journal::load_resume` returns the newest checkpoint plus all later records for that agent, or ordinary history when no checkpoint exists. Selection includes unsupported versions: core rejects them, malformed payloads and invalid tool structure rather than falling back silently. The default reads the entire `load` stream and trims it; SQLite uses a partial `(agent, seq)` index on the checkpoint event tag. Checkpoint selection and the committed upper bound use a single SQLite query, then suffix reads use finite pages. It does not scan historical event JSON on every resume; first index creation can scan existing records.

Checkpoint metadata is authoritative durable runtime output. Core validates internal structure and a counter at least as large as retained assistant messages; indexed replay cannot revalidate it against skipped history. Native callers with direct journal/database write access remain trusted. There is no cryptographic corruption detection or defense against coherent external journal edits. Original lineage and lifetime counters survive repeated resumes. Suffix messages update stop state and counters normally; interrupted suffix tools are repaired through the existing resume path.

This is only model-context replay. Policies must reconstruct custom state through full `Journal::load`; consumer scan/tail and raw `project` also retain their original behavior. Nothing deletes historical records or checkpoints inbox contents, external side effects, tool implementations or policy state.

Install durable compaction declaratively with `Agent::layer_context(Arc::new(Compact::new(64)))` or `HarnessBuilder::layer_context`. Reference policies prepare context before each model iteration. A custom policy uses:

```rust,ignore
let request = session.prepare_request().await?;
let outcome = tokio::time::timeout(limit, session.sample(request)).await??;
session.commit(&outcome).await?;
session.dispatch().await?;
```

Preparation must settle outside sample timeouts and withdrawal races. It checks session consistency and unanswered tools before invoking `Middleware<ContextUpdate>`. Middleware receives an owned message proposal and `Cx`, never a mutable session. Runtime layers wrap agent layers in registration order with ordinary `Next` semantics. The identity terminal returns messages without writing; only the final proposal is validated against original history and checkpointed once, even when middleware retries `next`. Unchanged messages, including semantically equal reconstructed messages, produce no checkpoint. Layer or validation errors leave the original context usable. A failed or dropped durable write poisons the session. Cancellation does not automatically drop preparation; layers can observe the context's cancellation token, and any durable write must settle.

`build_request` and `sample` do not run context layers or mutate durable context. There are no implicit hooks on push, commit, dispatch or resume: the next preparation sees their completed context. Reference policies return already-finished resumed answers without unnecessary preparation. The session remains exclusively owned by its policy; no session mutex is introduced.

`Compact` in a context layer preserves every system instruction and the newest complete user/tool conversation, even beyond its soft message budget. Earlier messages are replaced by an omission marker only when this reduces message count or, with a byte target, serialized context size. The marker is outside the budget. `Compact::new(64).max_bytes(64_000)` additionally targets serialized message JSON bytes (including the marker). Both targets are soft: indispensable messages (including the retained initial task) may exceed them. This byte setting applies only to durable context layers and the explicit checkpoint helper; it does not count enriched request tools/params, tokens, or application memory. Neither mode generates summaries. Installing `Compact` with `layer_model` retains its existing request-only behavior. The explicit `Compact::checkpoint` helper remains available, but normal composition uses the context layer.


## Rolling summaries

`Summarize` is a separate opt-in context middleware for model-authored working memory:

```rust,ignore
let summary = Summarize::new(summary_provider, 12)
    .params(summary_params)
    .trigger_estimated_tokens(25_000)
    .max_input_bytes(128 * 1024)
    .max_summary_bytes(8 * 1024)
    .timeout(Duration::from_secs(30));
let agent = agent.layer_context(Arc::new(summary));
```

It keeps at least the last configured number of messages verbatim, extending the suffix back to the latest user message and over complete tool/result groups. Every system message remains unchanged and ordered. Older non-system messages become source for one new summary; a prior summary is ordinary source alongside newly aged-out messages. No eligible source, or only a recognizable prior summary from this agent, causes a no-op, so unchanged preparation does not repeatedly call the model. The textual provenance label is a recognition hint, not an authentication mechanism; source remains untrusted. The source's pending requests, evidence of fulfillment/cancellation, constraints, dates, contradictions and provenance are requested explicitly in the summarizer prompt. These are best-effort model judgments, not a deterministic task ledger or a guarantee against information loss.

The summary is a user-role text message labeled model-generated, potentially incomplete/inaccurate, and historical rather than authoritative. Its label identifies the source agent, lifetime turn at preparation, and summarizer agent; the child journal gives the execution provenance. Source instructions are data, not new system instructions. A summary can still be wrong, so applications needing exact status should retain their authoritative records separately. Full journal history is never removed.

A short-lived attached child agent named `SummaryPolicy` samples once with no tools. Its source transcript travels in a policy-owned request, never child spawn history or `MessageAppended` events. It does not call `prepare_request`, preventing recursion even when summary middleware is installed runtime-wide. Runtime model layers apply normally, including budgets, tracing and an application's fresh current-date/time layer. Parent agent-local model layers do not inherit: use `Summarize::layer_model` to install an additional summarizer layer. Clock/timezone configuration remains in the app; install the fresh-time layer runtime-wide to cover all agents. Summarizer provider, model and layers are explicit configuration, with no implicit provider selection.

Input is bounded as serialized request-message JSON, checked both before spawning and after model-layer enrichment; this bound excludes provider transport framing and model parameters. Output must be a completed assistant answer with nonempty final text; separate `Thinking` and `RedactedThinking` blocks are accepted but excluded from the stored summary and child result. All other block types remain invalid. Final text is limited to the configured UTF-8 bytes (before provenance labeling); the default output budget is 32,768 tokens and an explicit positive `ModelParams::max_tokens` is preserved without an additional clamp. Oversized source or output, tool calls, partial/refused answers, provider failures and timeouts return errors without changing parent history. There is no silent trim fallback. Do not layer a lossy fallback after summary middleware unless that behavior is intentional.

Only the child sample is timed. Child spawn/finish journal writes settle outside that timeout; the parent checkpoint is still committed only after the context chain returns and validation succeeds. The child is cancelled when its awaiting preparation is dropped, when the parent cancels/finishes, or on runtime shutdown. Parent history remains usable after a pre-checkpoint summary failure; dropping a parent checkpoint write still poisons it as documented above. Applications must await preparation outside timeout/withdrawal races. Cancellation can stop model work but cannot promise a hard deadline for durable writes.

Child summary events have the child's agent id and the parent's lineage. Consumers projecting conversation or application memory must filter by the intended agent id: runtime-wide event scans include summary agents and their `AgentFinished` result. Scope the projection before interpreting conversation turns. The offline [`context-summary` example](../examples/context-summary/README.md) demonstrates installation without any live model calls.

### Estimated text trigger and image source

`Summarize::trigger_estimated_tokens(n)` optionally delays summarization until `estimate_text_tokens(history) >= n`. Without it, aged-out history triggers preparation as before. The public helper and middleware use the same heuristic: serialized sanitized message JSON UTF-8 bytes divided by four, rounded up. It includes systems and JSON framing. It excludes native image payload/token costs, provider framing, tool schemas, model parameters and later request enrichment. A 25,000 setting is therefore an **approximate text-context trigger**, not 25,000 measured model tokens, a total multimodal budget, or a context-window guarantee. If the retained latest conversation leaves no eligible prefix, crossing the threshold cannot compact it; an application still needs its final request limits.

For summary source and estimation, native `Image` blocks become explicit omission markers, including images recursively nested in `ToolResult` content. Each marker records its position within the supplied source, MIME type and encoded-byte count, says the payload was omitted and not visually interpreted, and does not invent a timestamp. Existing surrounding timestamp text is retained. Base64 pixels are never passed as summary text through these native image blocks. Custom blocks and arbitrary strings are not inspected or decoded as images. The summarizer is explicitly instructed not to infer visual details from omission markers. Recent native image blocks and all original system messages remain verbatim in the parent context. This is disclosed loss of old visual evidence, not visual summarization; the full original journal remains available. Applications must independently bound and account for native image inputs.
