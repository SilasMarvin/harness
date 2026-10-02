# Durable context summary

Run `mise exec -- cargo run -p context-summary-example --locked`.

This example uses only scripted providers: no credentials, network, or hardware. It installs `Summarize` as a context layer on a `Chat` agent, summarizes an older request and acknowledgement, retains the newest request verbatim, and reports the parent checkpoint. Child summarizer events are excluded by agent id when counting parent checkpoints.

Applications configure the summary provider/model, retained message count, input/output limits, and sample timeout. Install a fresh-time model layer on the runtime to apply it to both primary and summarizer calls. Custom policies await `session.prepare_request()` outside sampling timeouts. See [context checkpoints](../../docs/context-checkpoints.md) for ownership, cancellation, preservation, and resume guarantees.

For truncation without a model call, install `Compact::new(message_target).max_bytes(byte_target)` with the same `layer_context` builder. Both compaction modes preserve required system instructions and the latest complete conversation; `Compact` uses an omission marker while `Summarize` generates explicitly uncertain working memory. Model-authored status is best-effort, not a verified task ledger.

Optionally configure `.trigger_estimated_tokens(25_000)` to defer summarization based on `estimate_text_tokens`. This estimates serialized text context at four UTF-8 bytes per token; it excludes native image token costs and provider/tool overhead. Older native images become explicit unexamined-image omission markers in summary source; recent native blocks remain verbatim. Keep independent multimodal request limits.
