# Canonical Content and synchronous WASM spike

Historical review: the gate-based wiring below is superseded by
[wrapper-owned tool composition](../docs/code-mode.md); current native functions
return Promises and support concurrent execution.

This revision supersedes the dual-channel experiment preserved at `0556265d7c3dd69bdc52fe31e4ab1d8e4990fa2a`. Chosen base: `0aff1301a61cdf52497176ffed2674ccfc1a3a4b`; branch: `spike/wasm-content-types`. All work is local only.

## Exact API and shape

The base had `Tool::call(Value, Cx) -> Result<Content>`, `Content = Vec<Box<dyn Block>>`, tagged Text/Image/ToolUse/ToolResult blocks and an OutputValidator accepting Content. It had no explicit structured JSON value or output schema. This revision keeps that return type and journal/result shape, adding a single canonical tagged `Json { value: Value }` block. There is no ToolOutput wrapper or structured field on ToolResult/completion events.

`json_content(impl Serialize) -> Result<Content>` serializes Rust domain data once. `Block::to_json` and `Block::to_model_content` derive projections from that block. Unsupported custom programmatic projections fail explicitly. Default model projection preserves native blocks; providers still reject unsupported types. Typetag and UnknownBlock remain the erasure/forward-compatibility mechanisms. Older readers can preserve a Json tag but cannot interpret it automatically.

`Tool::output_schema() -> Option<Value>` defaults to None; ToolSpec retains optional output metadata. ValidateOutput retains its custom Content validator and additionally validates the programmatic projection against Draft 7. No schema differs from a schema accepting null; empty Content is an empty array, not null.

| Canonical Content | JavaScript value | Provider projection |
|---|---|---|
| One Json object/array/scalar/null | Exact domain value | Compact JSON text derived from that block |
| One Text, even JSON-looking text | String, without heuristic parsing | Native text |
| One Image | `{type:"image", media_type, data}` using existing base64 | Native image |
| Zero blocks | `[]` | Empty content |
| Multiple blocks | Ordered array of block projections | Ordered display/native blocks |

A singleton JSON domain array remains an array. A multi-block array can be heterogeneous; consumers use the tool schema. No content envelope or discovery protocol is added. Unknown custom projections fail rather than silently dropping content.

```javascript
const record = tools.structured({});
const numbers = tools.structured({kind: "array"});
const mixed = tools.mixed({}); // [{count: 3}, taggedImage]
image(mixed[1]);              // explicitly emits a native image
text("count=" + mixed[0].count);
return {sum: numbers.reduce((a, b) => a + b, 0), value: record.value};
```

`image()` accepts exactly three fields with tag, MIME and base64 data. Host validation enforces strict base64, supported MIME/signatures, encoded/decoded limits, image count and serialized output budget, independently of guest helpers. Returning an image-shaped JSON value does not implicitly emit native media. Strings stay Text; non-string returns become Json; undefined emits nothing. Opaque media handles are removed.

## Typed Rust authoring

`harness_tools::JsonTool<F>` erases an async function returning `Result<O>` with `O: Serialize + Send` into the existing Tool registry. Serialization produces one canonical Json block; no generic registry redesign or derive macro is required.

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

A consumer can optionally derive its schema with a chosen schema library configured for Draft 7. This spike adds no schema-derive dependency. Input decoding remains ordinary consumer code. Mixed native output uses Tool directly or json_content plus native blocks.

## Sanitization, providers and journals

Sanitize the canonical Json in ToolCall middleware before either projection. The regression fixture verifies the same redacted representation in the guest value, completion telemetry, provider request and journal. Model-only LowerBlocks transforms display and cannot retroactively redact stored journals or earlier guest calls.

LowerBlocks is fallible and atomic. Legacy callbacks returning None for an encountered Json block fail closed, including explicit null; an explicit clone/identity callback documents safe pass-through. Text-only redactors must add a Json case. There is no separate mapper for an independently mutable channel. Both native providers derive display once and preserve mixed images/base64/order. Token estimation counts Json once.

ToolSpec Rust literals must supply its new optional field. Tool::call and OutputValidator retain the base Content signature. Block's new projection methods have defaults. Journals remain one authoritative Content payload. Cx gains a generic transient invocation-extension map for inherited guards, not persistent session state.

## Runtime and policy

Wasmtime 42 hosts rquickjs 0.14 compiled to wasm32-unknown-unknown. VM setup accepts explicit path or bytes. OnlyCode must be installed as both model and tool middleware. Native names are checked against the supplied capability list at the host boundary before dispatch; guessing a registered hidden tool fails.

Nested invocations retain original Cx/agent/extensions/lineage/cancellation, unique host IDs and parent IDs, and start the entire runtime-plus-agent middleware chain. They do not call Tool directly or use next-only shortcuts; they do not reacquire the outer semaphore or fabricate model journal pairs. A private inherited invocation guard rejects wrapper and alias re-entry before another Store; independent outer calls have independent guards.

Synchronous guest bindings await asynchronous host imports serially. No detached tasks are owned by the bridge. Fuel/deadlines allow a single Tokio worker to cancel CPU loops. Cancellation during host await drops owned work. Fatal Cancelled/Journal errors cannot become caught JS success. Completed native effects remain after script failure; partial output is discarded. Bash is explicit and the fixture uses only printf in a temporary directory.

## Evidence and readiness

Final workspace all-target tests passed **445 tests across 47 targets**, no failures/ignores/filters. Hegel used normal engine setup: frontend 0.47.4 pins engine 0.43.7, both cached. Earlier statements that engine 0.47.4 was missing were our mistaken pin interpretation; no repository dependency changed. Normal durability properties pass. Providers use localhost mocks, never live model calls.

Runtime coverage includes 52 main cases and two default-media boundaries plus single-worker cancellation and direct-native gate tests, three budget tests, normal approval/input/output middleware, missing and hidden tools, ordinary/fatal errors, wrapper/alias re-entry, object/array/null/empty/mixed media, invalid base64/MIME/signatures, limits, cleanup and explicit Bash. Focused canonical sanitization and both-provider regression tests pass. Intermediate Anthropic failures exposed and fixed a real missing projection; mock waits are bounded. Historical failures remain in evidence.

Linux ARM64 codemode library cross-check passes using official checksum-verified Zig for Linux headers. It is compile-only: no Linux runtime was available. Rust 1.95 was used. Runtime MSRV deliberately becomes 1.91 (Wasmtime 42 requirement); the existing workspace remains 1.89. Native runtime library check passes with Rust 1.91.0; execution tests used Rust 1.95. At the readiness checkpoint, full workspace tests pass 445/47 targets, strict workspace and guest Clippy pass, workspace check passes, 2 doc tests pass and rustdoc has no warnings; both formatting checks pass. Native Rust1.91 and updated Linux ARM64 library checks pass.

Production acceptance still needs actual Linux ARM64 execution, runtime/distribution and policy wiring decisions, native-tool allocation/cancellation guarantees, application-specific limits and sandbox/security review. Image validation checks signatures, not complete decoding. Declarations do not compile/type-check JavaScript; complex schemas are conservative. Numeric precision follows normal JSON/JavaScript. Synchronous module compilation belongs at startup.

No persistent JS store, discovery service, observer migration, unrelated context-retention work, publication or production edit is included.


## Independent readiness follow-up

The follow-up bounds ordinary error Display formatting and JSON escaping before extra allocations, preserves native ShutDown/Cancelled/Journal error kinds as fatal across the WASM boundary, and rejects extra image helper input fields instead of silently stripping them. Regressions assert actual middleware-observed error enum kinds and bounded large errors.

`Vm::from_bytes_with_limits(bytes, Limits)` accepts one checked startup policy. Defaults support a 2 MiB decoded screenshot with 4 MiB bridge/output bounds, 64 MiB QuickJS heap and 128 MiB linear memory, bounded 4 KiB diagnostics (minimum startup value 64 bytes) and 2 billion fuel yielding every 100,000 instructions. The two-second wall deadline remains. The previous 500-million fuel cap was insufficient for the real 2 MiB conversion; its failed test is preserved. Source/argument limits, stacks, fuel/yield, deadline, call/block/image counts and media sizes flow from that same value through host, guest and schema. Per-call options can only reduce ceilings. Existing small fixtures use an explicit small policy; an additional real guest test exercises exactly 2 MiB and one byte over. Encoded size and guest envelope bounds are derived with checked arithmetic. This is a small startup value, not a runtime configuration framework.

The guest has been rebuilt and the full follow-up suite passes 445 tests with no failures/ignores/filters. Runtime integration asserts 52 main cases and two additional default-media boundaries, plus single-worker cancellation and direct-native gate tests. The 2 MiB boundary is a synthetic PNG-signature payload; validation is deliberately not a complete image decoder. Large error formatting/escaping and startup validation have unit regressions. Strict workspace/guest Clippy, check, doc tests, rustdoc and formatting pass. Native Rust1.91 and updated Linux ARM64 library checks pass. The earlier 442-test result is preserved for source-ready13f0f10.

The focused minimum-diagnostic regression rejects 1/63 bytes and accepts 64 bytes, ensuring fixed fallback messages fit. The native ShutDown regression verifies a returned native error remains fatal across WASM; it does not exercise full runtime shutdown during host await. Final guest artifact SHA256: `4cff1b7bad313e1ebac5026c8b5d9cfe2b466c4bc1f4ba5bc80e35de5af8776a`, 1,239,740 bytes, exactly clock/tool imports. The earlier interrupted recapture is retained as tooling evidence, not an accepted aggregate run.
