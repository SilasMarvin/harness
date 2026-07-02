## Goal
Add a `tools` crate to the workspace that provides three `harness_core::Tool` implementations — `read_file`, `edit_file`, `bash` — faithful to the pi reference files, using thiserror for typed errors and surfacing JSON for recoverable error kinds.

## Context
`harness-core` already defines the `Tool` trait, `Content = Vec<Box<dyn Block>>`, `Error::Tool(String)`, and `Cx` (which carries the cancellation token). The user dropped three reference files at the repo root (`read_file_tool.rs`, `edit_file_tool.rs`, `bash_tool.rs`) copied from pi. Those references use a different surface — `ToolError::{InvalidArguments, Recoverable, Execution, Cancelled}`, `ToolOutput::{Text, StructuredJson}`, and a `call(args, tool_use_id, cancel)` signature — but the *behavior, constants, error kinds, and test cases* are the contract we need to preserve. This turn scopes the work to the tools crate only; the initial agent, sub-agent-as-tool, and CLI binary come in later turns.

## Hard Requirements
- New crate at `crates/tools/` with a `Cargo.toml` and `src/lib.rs` that depends on `harness-core`.
- `ReadFileTool`, `EditFileTool`, `BashTool` implement `harness_core::Tool` (`name`, `schema`, `call(input, cx) -> Result<Content>`).
- Each tool's `call` body, constants, error kinds, atomicity guarantees, and truncation/byte-cap logic are faithful to the corresponding reference file. Tests from each reference are ported.
- A new thiserror enum `ToolError` with variants `InvalidArguments { message }`, `Recoverable { value: serde_json::Value }`, `Execution { message }`, `Cancelled { reason }`. `Display` emits the JSON form for `Recoverable` (matches reference intent — model sees structured `{ "kind": "...", ... }`); other variants emit a short message.
- All tool errors are surfaced to the harness as `Error::Tool(self.0.to_string())`. The runtime already turns those into `ToolResult { is_error: true, content: [Text { text }] }`, so the model sees the JSON as a single text line.
- Tools emit Text blocks for all successful outputs (read_file's formatted page, edit_file's `{ path, replacements }` JSON, bash's `{ exit_code, stdout, stderr, ... }` JSON).
- Cancellation flows via `cx.cancel_token()`. Bash polls it inside its `tokio::select!`. Read_file accepts the token (matching the reference) but does not poll it — read + format is a short synchronous path. Edit_file is a single short read+write and discards `Cx`.
- `tempfile` added as a workspace dev-dependency in `Cargo.toml` and as a `dev-dependencies` entry in `crates/tools/Cargo.toml`.
- `mise check` and `mise test` pass clean for the workspace after the change.

## Success Criteria
- `mise check` passes (workspace compiles, all targets).
- `mise test` passes; the ported tests from each reference file all pass under the harness-core trait surface.
- Behavior matches the reference for: byte/line caps, UTF-8 rejection, atomic-rename with sibling-temp + fsync, permission preservation, timeout enforcement, output stream truncation markers, cancellation handling, error-kind coverage.
- After verification, the three reference files at the repo root (`read_file_tool.rs`, `edit_file_tool.rs`, `bash_tool.rs`) are removed in the same change.

## Out of Scope
- The `sub_agent` tool, the initial agent wiring, and the CLI binary (`examples/*` or otherwise).
- Adding a `Structured` block type to `harness-core::content`.
- Wiring `agent_as_tool` into a real sub-agent harness — that is the next turn.
- Persisting or restoring cancellation state across tool invocations.
- Any sandboxing, allow-listing, or path-confinement policy on the bash tool.

## Elephants in the Room
- The reference passes `tool_use_id` to `Tool::call`; we don't need it — `harness-core` carries the id on `ToolInvoke` and matches it to results via `ToolResult { id, ... }`. The parameter is dropped.
- The reference uses `ToolOutput::StructuredJson` to type-distinguish bash/edit output. We collapse to a single `Text` block carrying JSON. Downstream consumers (the model) get the same string either way; programmatic consumers would need to parse it. Acceptable for this turn.
- `ToolError::Recoverable`'s JSON Display impl means the model's view of a recoverable error is a JSON line, not a human sentence. That matches pi's reference behavior and is what we want — the model can branch on `kind`.
- The reference's edit_file uses `Uuid::new_v4()` for the temp filename. `uuid` is already a workspace dep, no change needed there.
- The reference's bash tool spawns with `kill_on_drop(true)` and calls `start_kill()` on timeout/cancel, then `wait().await` to reap. We keep that sequence; without it the child becomes a zombie.
- Reference has one `#[cfg(unix)]` test (`preserves_unix_mode`) for edit_file. We port it under the same cfg guard.
- Bash cancellation returns `ToolError::Cancelled` as an Err (not a successful output). The harness runtime turns that into a `ToolResult { is_error: true }` for the model — correct behavior, matches reference intent.
- We do not export `ToolError` from the tools crate's public API beyond what the implementations need internally; the public surface is the three `Arc<dyn Tool>` constructors.