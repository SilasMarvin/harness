# Context summary

Run `mise exec -- cargo run -p context-summary-example`.

A `Chat` agent with `Summarize` installed as a context layer, driven by scripted providers, so it needs no credentials or network. Before its model call, the older request and reply are replaced by a summary. `keep_latest_user()` keeps the newest request and the assistant's acknowledgement verbatim, even with a zero-token recent suffix. Harness journals the change as a context checkpoint before adopting it. See [context checkpoints](../../docs/context-checkpoints.md).

Custom policies await `session.build_request()` before starting any sample timeout or cancellation race. Context preparation may write a durable checkpoint; dropping it mid-write poisons the session. A sample-only timeout can wrap `session.sample(request)` after preparation finishes, with `commit` and tool dispatch awaited separately.
