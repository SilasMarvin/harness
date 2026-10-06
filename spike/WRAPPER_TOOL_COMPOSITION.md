# Wrapper-owned native tools: local review checkpoint

This revision is isolated on `spike/wrapper-owned-tools`, based on the accepted
local incremental-results revision `6388c0d624471d14044c74742da715e7a3185436`.
Published PR head `d9a7c453b44bd53da9a42292aff54720b48ee590` is unchanged. No push,
merge, deployment, live model call or Buddy pin change was performed.

## Source and API

Implementation: `d974bcd98d6c2fd2b78e2d22e8e7e768d2529d32`.
Tested source: `b2640ac68a05ac921ccd9bfaf251893fd69f0c87`, tree
`dd9e1f68233807a78e0dfc856710197bf0309342`. The second source commit changes only
the new test's borrowed-slice expression to satisfy strict Clippy.

`CodeTool::new(vm, &[Arc<dyn Tool>])` now retains its supplied tool instances.
`CodeTool::with_name` supports multiple independently named wrappers. These are
ordinary `Tool` implementations; agent registration controls model visibility.
`OnlyCode` is removed. No type rename, compatibility alias or harness flag was
added. [Current usage and migration](../docs/code-mode.md) describe the API;
the executable `harness-codemode` composition example uses a scripted provider.

The general-purpose core hook `Cx::with_tool_scope(Arc<ToolSet>)` selects nested
lookup without replacing the invoker. A private invocation extension preserves
scope through cloned and nested contexts. `invoke_tool` supplies the selected
set to `ToolInvoke.tools`, which the existing terminal and schema/output
middleware already use. The full middleware chain and shared ownership ledger
remain intact. Unknown scoped names cannot fall back to the agent registry.
This mechanism applies to any composite tool, rather than a specific consumer.

Names do not identify a runtime type: a native tool named `code` is accepted.
The existing inherited guard still prevents nested code-wrapper entry, including
named wrappers and aliases. Independent outer wrappers can execute concurrently.
The guest source/artifact, Promise scheduler, Wasmtime execution, ownership
implementation, outer dispatch and provider/journal adapters are unchanged.

## Validation and review passes

All checks used two jobs, the existing `/tmp/harness-wasm-spike-target`, locked
offline dependencies and normal native Hegel setup. `mise` was unavailable.
The whole-workspace tests used authorized sandbox escalation for localhost
provider mocks. No live provider was contacted.

- 490 workspace tests across 53 targets, zero failures/ignores/filters.
- 23 code-mode tests across five targets, including seven new composition cases.
- All 74 offline code-mode probes pass.
- Two workspace doc tests pass; strict Clippy and rustdoc deny warnings.
- Nightly formatting and exact-base diff checks pass.
- Executed offline composition example advertises `number_code`, `text_code`
  and `echo`; canonical results include `[4, 6]`, `"HELLO"` and ordinary echo text.

The author API pass checked wrapper-only and mixed registration, two independently
scoped same-name tool instances with different input/output schemas, and the
absence of global native registration or request filtering. The lifecycle pass
checked copy-on-write context scope, invoker/ownership preservation, native
delegation, middleware rewrites, unknown-name failure, original identity and
parent IDs, owned TaskTool overlap/floating cleanup, and two-wrapper cancellation
with durable result pairing. The documentation pass checked public API comments,
the executable example, migration guidance and historical-review notices.
Independent API/composition and lifecycle/concurrency reviews remain pending.

The pinned guest remains 1,350,885 bytes, SHA-256
`1b725a77b4cf530f814690a677bca8c34db73adc01b91cadf2ee3b2c8037aa83`.
It was not rebuilt. No new Linux execution or MSRV validation was performed.
Native Future continuations still progress at bridge polling points; floating
calls are canceled at top-level settlement, completed effects remain, and owned
cleanup can extend beyond the script deadline. Tool scope does not sandbox native
tools or trusted middleware. Those behaviors were not redesigned here.

The raw evidence is packaged locally in `review-deliverables-wrapper/validation`
with its original bytes, including historical fixture/authoring/lint attempts.
[Machine-readable receipt](evidence/wrapper-tools-summary.json) records exact
source, counts, limitations and pending independent reviews. The heavy Rust
slot was released after all checks; no build is active.

## Exact validation commands

Commands ran from the isolated checkout. Redirection of each command's stdout
and stderr to the named raw logs is omitted here; the runtime declaration output
was retained alongside them.

```sh
unset DOCS_RS HEGEL_C_LIB_DIR OPENAI_API_KEY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
export CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target
export CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0
export HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_async_guest.wasm"
export HARNESS_SPIKE_EVIDENCE="$PWD/spike/evidence/wrapper-tools/runtime"
mkdir -p "$HARNESS_SPIKE_EVIDENCE"

cargo +stable test --locked --offline -j2 -p harness-codemode --all-targets \
  -- --test-threads=2 --nocapture
cargo +stable run --locked --offline -j2 -p harness-codemode --example composition
cargo +stable clippy --locked --offline -j2 --workspace --all-targets -- -D warnings
cargo +stable test --locked --offline -j2 --workspace --all-targets \
  -- --test-threads=2 --nocapture
cargo +stable test --locked --offline -j2 --workspace --doc
RUSTDOCFLAGS='-D warnings' cargo +stable doc --locked --offline -j2 --workspace --no-deps
cargo +nightly fmt --all -- --check
git diff --check 6388c0d624471d14044c74742da715e7a3185436
```
