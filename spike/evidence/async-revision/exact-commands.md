# Async revision validation commands

Source checkpoint: `7246e3dff3108e8629da9e4674965394b5686aa9`.
Lint follow-up source: `7871aa518fa1d876a2e01a2c9931433e771dc2b6`.
Base PR head: `05d72fa73d7a5bdd7f62367d622b977d44bbf0f0`.
Heavy builds run serially with jobs=2. No dependency caches were cloned.

```sh
unset DOCS_RS HEGEL_C_LIB_DIR OPENAI_API_KEY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
export CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0
export CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target
export HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_async_guest.wasm"
export HARNESS_SPIKE_EVIDENCE="$PWD/spike/evidence/async-revision"
export CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang
cargo +stable build --locked --offline -j2 --manifest-path spike/guest/Cargo.toml --release --target wasm32-unknown-unknown
cargo +stable test --locked --offline -j2 -p harness-core --test ownership
cargo +stable test --locked --offline -j2 -p harness-tools sub_agent::tests
cargo +stable test --locked --offline -j2 -p harness-codemode -- --test-threads=2
cargo +stable test --locked --offline -j2 --workspace --all-targets -- --test-threads=2 --nocapture
cargo +stable clippy --locked --offline -j2 --workspace --all-targets -- -D warnings
cargo +stable clippy --locked --offline -j2 --manifest-path spike/guest/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
cargo +stable test --locked --offline -j2 --workspace --doc
RUSTDOCFLAGS='-D warnings' cargo +stable doc --locked --offline -j2 --workspace --no-deps
cargo +nightly fmt --all -- --check
cargo +nightly fmt --manifest-path spike/guest/Cargo.toml -- --check
git diff --check
CARGO_TARGET_DIR=/tmp/harness-msrv191-spike-target cargo +1.91.0 check --locked --offline -j2 -p harness-codemode --lib
CC_aarch64_unknown_linux_gnu="$PWD/../validation-toolchain/zig-cc" \
 AR_aarch64_unknown_linux_gnu=/opt/homebrew/opt/llvm/bin/llvm-ar \
 ZIG_GLOBAL_CACHE_DIR=/tmp/task5-zig-global ZIG_LOCAL_CACHE_DIR=/tmp/task5-zig-local \
 cargo +stable check --locked --offline -j2 -p harness-codemode --lib --target aarch64-unknown-linux-gnu
```

The all-target suite requires sandbox permission for ephemeral localhost mock
listeners. Provider credentials are unset and test endpoints are local mocks.
The first full run failed three localhost binds with EPERM; the permitted retry
is the accepted run. No live provider endpoint was called.

The stable alias is Rust 1.95.0 (59807616e, 2026-04-14) and has the WASM target.
The 1.95.0 alias has the same compiler but lacks that target; its E0463 and a
failed rustup target-install attempt are preserved. The installed stable alias
was the successful permitted alternative. Linux ARM64 and Rust 1.91 checks are
library compile checks, not runtime execution evidence. Hegel uses its actual
normal native engine setup: frontend 0.47.4, native engine 0.43.7.

All earlier failed fixture, lint, toolchain and sandbox attempts are retained as
separate logs. Only the final named passing runs contribute to summary counts.
The separate Writer fix has its own checkout, commits and evidence; its tests
and source are not included in this async revision's aggregate.
