# Combined Writer / final serialization validation

Tested source: `30dd52315e1aedb74272eb223cde608bd3b923a0`, tree
`74c337a148f2c366a49077f7c2693916dae3bf64`. Builds were serial, jobs=2,
locked and offline. New tests use mock providers only.

```sh
unset DOCS_RS HEGEL_C_LIB_DIR OPENAI_API_KEY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
export CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target CARGO_BUILD_JOBS=2
export CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0
export HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_async_guest.wasm"
export HARNESS_SPIKE_EVIDENCE="$PWD/spike/evidence/async-writer-integration"
export CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang
cargo +stable test --locked --offline -j2 -p harness-core --test writer_shutdown --test record --test durability --test lifecycle --test ownership -- --test-threads=2
HARNESS_CODE_GUEST="$PWD/../harness-async-spike/spike/artifacts/harness_async_guest.wasm" \
 cargo +stable test --locked --offline -j2 -p harness-codemode --test offline final_serialization_rechecks -- --nocapture
cargo +stable build --locked --offline -j2 --manifest-path spike/guest/Cargo.toml --release --target wasm32-unknown-unknown
cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/harness_content_guest.wasm" spike/artifacts/harness_async_guest.wasm
cargo +stable test --locked --offline -j2 -p harness-codemode --test offline final_serialization_rechecks -- --nocapture
cargo +stable clippy --locked --offline -j2 --manifest-path spike/guest/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
cargo +stable clippy --locked --offline -j2 --workspace --all-targets -- -D warnings
cargo +stable test --locked --offline -j2 --workspace --all-targets -- --test-threads=2 --nocapture
cargo +stable test --locked --offline -j2 --workspace --doc
RUSTDOCFLAGS='-D warnings' cargo +stable doc --locked --offline -j2 --workspace --no-deps
CARGO_TARGET_DIR=/tmp/harness-msrv191-spike-target cargo +1.91.0 check --locked --offline -j2 -p harness-codemode --lib
CC_aarch64_unknown_linux_gnu="$PWD/../validation-toolchain/zig-cc" \
 AR_aarch64_unknown_linux_gnu=/opt/homebrew/opt/llvm/bin/llvm-ar \
 ZIG_GLOBAL_CACHE_DIR=/tmp/task5-zig-global ZIG_LOCAL_CACHE_DIR=/tmp/task5-zig-local \
 cargo +stable check --locked --offline -j2 -p harness-codemode --lib --target aarch64-unknown-linux-gnu
cargo +nightly fmt --all -- --check
cargo +nightly fmt --manifest-path spike/guest/Cargo.toml -- --check
git diff --check
```

The frozen-guest invocation is expected to fail the new getter rejection test.
It is red evidence, not a passing acceptance run. The rebuilt invocation passes
all eight probes. Original Writer red/green logs remain in the preserved Writer
checkout; summary.json records their exact paths and commit/tree identities.
The full workspace requires sandbox permission for ephemeral localhost mock
listeners. No live provider, credentials, push, merge or deployment was used.
Hegel runs normal engine setup (frontend 0.47.4 / native 0.43.7).
Linux and Rust 1.91 checks are native-library compilation only. Runtime execution
uses macOS ARM64 / Rust 1.95.0. Declaration evidence is whitespace-normalized.
