# Context summary

Run `mise exec -- cargo run -p context-summary-example`.

A `Chat` agent with `Summarize` installed as a context layer, driven by scripted providers, so it needs no credentials or network. Before its model call, the older request and reply are replaced by a summary, the newest request is kept verbatim, and the change is journaled as a context checkpoint. See [context checkpoints](../../docs/context-checkpoints.md).
