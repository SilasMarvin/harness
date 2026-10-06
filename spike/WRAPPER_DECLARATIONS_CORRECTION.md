# Native code declaration correction and clean local series

Independent API review of `a41326a7feabcc511b5bd87050db0e3bfcdc5e2e` identified
one remaining inconsistency: a supplied native tool named `code` executed, but
`declarations` filtered out its documentation and types. The strengthened
composition regression reproduces this failure before the fix. Removing that
filter includes every supplied tool in the generated API. The regression checks
the actual model-advertised wrapper description for the native documentation,
function declaration, numeric input and structured Promise output types.

Correction/tested commit: `f2cbc8528ae958220fd17bd371161071e5ecb40d`, tree
`df540aaa36cf1e8acaacd6cbea99d02de6949c77`. It changes only two files: one loop
and the existing native-name test. Runtime scope, ownership, Promise scheduling,
guest source/artifact and dependencies are unchanged. The previous freeze and
its raw evidence remain preserved in `review-deliverables-wrapper`.

## Clean review series

The independent checkout `harness-composition-review-series`, branch
`review/composable-code-tools`, starts at published
`d9a7c453b44bd53da9a42292aff54720b48ee590`. Each stage reproduces the exact tree
of its preserved source revision; nothing is published or merged.

| Commit | Purpose | Identical source tree |
| --- | --- | --- |
| `4614f859a0bb48f43b07d114856326eeec813808` | Incremental tool-result persistence | Accepted `6388c0d6` |
| `28f0c6898af22faae2e1fa9d2a1fe4ac0ca93611` | Wrapper-owned tools and scoped middleware lookup | Reviewed `a41326a7` |
| `ef88bb3d6bc34440b6adda16abb54ebfbaa05ecb` | Native `code` declaration correction | Tested `f2cbc852` |

The clean source head `ef88bb3d6bc34440b6adda16abb54ebfbaa05ecb` has the same
full tree as the tested commit. The final receipt commit adds only this review
document and its machine-readable summary. Tests ran in the preserved
`harness-wrapper-tools-spike` checkout, not an unverified reimplementation.

## Validation

- 490 workspace tests across 53 targets; zero failures, ignores or filters.
- 23 affected code-mode tests; all seven composition cases pass.
- All 74 offline code-mode probes pass.
- Two doc tests; strict Clippy, warning-free rustdoc, formatting and diff checks.
- Offline composition example executes both wrappers and an ordinary tool.
- Native `harness-codemode --lib` check passes with installed Rust 1.91.0,
  matching that crate's declared MSRV of 1.91.
- `harness-codemode --lib` cross-check passes for Linux ARM64 with installed
  stable Rust and the existing Zig/LLVM compiler route. This is compile-only.

All builds were serial with two jobs, locked/offline dependencies and the
existing target directories. Normal native Hegel setup was retained; no
`DOCS_RS` or `HEGEL_C_LIB_DIR` override was used. Whole-workspace tests used
authorized sandbox escalation for localhost mock-provider listeners. No new
dependencies or toolchains were downloaded. Workspace MSRV 1.89 was not separately
checked; the requested code-mode MSRV check also compiled its core dependency.
No Linux runtime was exercised. The unchanged guest SHA-256 is
`1b725a77b4cf530f814690a677bca8c34db73adc01b91cadf2ee3b2c8037aa83`.

Independent lifecycle review accepted the prior wrapper freeze: derived scope
retains the shared invoker, ownership, cancellation and Writer, copy-on-write
isolates scope, and there is no semaphore reentry or resume regression. The
declaration-only correction does not alter those paths. Final independent API
recheck and the parent's publication gate remain pending. Existing limitations
in [code-mode documentation](../docs/code-mode.md) remain applicable, including
cooperative native-Future polling and cleanup beyond the script deadline.

[Receipt](evidence/wrapper-declarations-correction-summary.json) records exact
identities and counts. New raw evidence and the clean series artifacts are in
`review-deliverables-wrapper-correction`; old artifacts were not overwritten.
The Mac heavy Rust slot is released and no build remains active. No push, PR
update, merge, deployment, live model call, credentials or Buddy pin change.

## Commands

Commands ran from `harness-wrapper-tools-spike`, with individual stdout/stderr
logs retained in the new delivery folder. The first exact regression command
ran with the old declaration filter and is intentionally red.

```sh
unset DOCS_RS HEGEL_C_LIB_DIR OPENAI_API_KEY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
export CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target
export CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0
export HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_async_guest.wasm"
export HARNESS_SPIKE_EVIDENCE="$PWD/../review-deliverables-wrapper-correction/validation/runtime"

cargo +stable test --locked --offline -j2 -p harness-codemode --test composition \
  wrapper_only_retains_native_instances_and_does_not_reserve_code_name -- --exact --nocapture
cargo +stable test --locked --offline -j2 -p harness-codemode --all-targets \
  -- --test-threads=2 --nocapture
cargo +stable test --locked --offline -j2 --workspace --all-targets \
  -- --test-threads=2 --nocapture
cargo +stable run --locked --offline -j2 -p harness-codemode --example composition
cargo +stable clippy --locked --offline -j2 --workspace --all-targets -- -D warnings
cargo +stable test --locked --offline -j2 --workspace --doc
RUSTDOCFLAGS='-D warnings' cargo +stable doc --locked --offline -j2 --workspace --no-deps
CARGO_TARGET_DIR=/tmp/harness-msrv191-spike-target \
  cargo +1.91.0 check --locked --offline -j2 -p harness-codemode --lib
CC_aarch64_unknown_linux_gnu="$PWD/../validation-toolchain/zig-cc" \
  AR_aarch64_unknown_linux_gnu=/opt/homebrew/opt/llvm/bin/llvm-ar \
  ZIG_GLOBAL_CACHE_DIR=/tmp/task5-zig-global ZIG_LOCAL_CACHE_DIR=/tmp/task5-zig-local \
  cargo +stable check --locked --offline -j2 -p harness-codemode --lib \
  --target aarch64-unknown-linux-gnu
cargo +nightly fmt --all -- --check
git diff --check a41326a7feabcc511b5bd87050db0e3bfcdc5e2e
```
