# Canonical typed tool results

Tool::call still returns Content, an ordered vector of erased Block values. Use json_content(impl Serialize) or the JsonTool async adapter to produce one Json block from a Rust domain value. This block is the single source for journal storage, programmatic values, provider display and token estimates.

## Projection contract

One Json block projects directly to its object, array, scalar or explicit null. One Text projects to a string, including text that looks like JSON. One Image projects to the conventional `{type:"image", media_type, data}` object with existing base64 data. Zero blocks project to `[]`; several blocks project to an ordered array. Unknown/custom blocks need an explicit Block::to_json implementation; unsupported projections fail.

Block::to_model_content derives display blocks without mutating the source. Json becomes compact JSON Text; native Image stays Image. Both provider adapters apply the projection once. Typetag and UnknownBlock remain the existing serialization and forward compatibility path. Older readers preserve a new tag but cannot automatically interpret it.

## Authoring

```rust
#[derive(serde::Serialize)]
struct Count { count: usize }

let tool = harness_tools::JsonTool::new(
    "count", "Count fixture items", serde_json::json!({"type":"object"}),
    |_input, _cx| async { Ok(Count { count: 3 }) },
).with_output_schema(serde_json::json!({
    "type":"object", "required":["count"],
    "properties":{"count":{"type":"integer"}}, "additionalProperties":false
}));
```

The optional output schema can be supplied manually or derived by a consumer using a schema library configured for Draft 7. The adapter itself needs only Serialize. Typed input decoding stays consumer code. Mixed JSON/media output uses Tool directly, combining json_content and native blocks.

## Migration and middleware order

Existing Tool::call, Content and OutputValidator signatures stay unchanged. ToolSpec literals must supply output_schema (usually None); Tool::output_schema defaults to None. ValidateOutput additionally checks the exact programmatic value against a supplied Draft7 schema. No schema differs from explicit-null acceptance; empty Content does not become null.

Sanitize canonical Json in ToolCall middleware before validation/projection/completion journaling if all consumers need redaction. Model-only LowerBlocks transforms outgoing display, not earlier guest values or stored journals. Its apply method is now fallible and atomic. A callback returning None on Json fails closed; add a Json redaction or explicit clone/identity case. Block's new projection methods have defaults, so existing implementations need not change unless programmatic use is intended.

Cx::invoke_tool starts the complete runtime-plus-agent chain, keeping original context and cancellation with unique host IDs and parent IDs. It bypasses only reacquisition of the already-held outer semaphore, not middleware. It creates no synthetic model tool-use/result journal pairs. The invocation-extension map is transient inherited context, separate from global runtime extensions and persistent sessions.

`Cx::with_tool_scope` selects a supplied collection for nested invocation lookup,
including input/output middleware and further native calls. It preserves the
invoker and shared ownership tracking; missing names never fall back to the
agent registry. [CodeTool](code-mode.md) uses this mechanism to own its native
tools independently of model-visible agent registration.
