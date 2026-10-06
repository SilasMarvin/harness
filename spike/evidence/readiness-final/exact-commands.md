# Accepted local validation

Base: 0aff1301a61cdf52497176ffed2674ccfc1a3a4b. Rust/Cargo1.95.0, guest rquickjs0.14.0, Wasmtime42.0.0. Actual runtime execution is macOS ARM64. Linux ARM64 and Rust1.91 are native-library compile checks, not execution tests.

Common environment:

```sh
unset DOCS_RS HEGEL_C_LIB_DIR OPENAI_API_KEY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0
export CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target
export HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_content_guest.wasm"
export HARNESS_SPIKE_EVIDENCE="$PWD/spike/evidence/readiness-final"
```

```sh
CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang \
 cargo build --locked --offline -j2 --manifest-path spike/guest/Cargo.toml \
 --release --target wasm32-unknown-unknown
cargo test --workspace --all-targets --locked --offline -j2 -- --nocapture
cargo check --workspace --all-targets --locked --offline -j2
cargo clippy --workspace --all-targets --locked --offline -j2 -- -D warnings
cargo test --workspace --doc --locked --offline -j2
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked --offline -j2
CC_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/clang \
 cargo clippy --manifest-path spike/guest/Cargo.toml --target wasm32-unknown-unknown \
 --locked --offline -j2 -- -D warnings
cargo +nightly fmt --all -- --check
cargo +nightly fmt --manifest-path spike/guest/Cargo.toml -- --check
git diff --check
```

The final unfiltered all-target run passes445tests/47targets. Doc tests pass2. All checks above pass. The native Hegel engine is built and loaded normally: frontend0.47.4 pins engine0.43.7. No DOCS_RS skip or engine-path override is used. Tests requiring local listeners used sandbox approval; no live model provider was called.

```sh
CARGO_TARGET_DIR=/tmp/harness-msrv191-spike-target \
 cargo +1.91.0 check --locked --offline -j2 -p harness-codemode --lib
CC_aarch64_unknown_linux_gnu="$PWD/../validation-toolchain/zig-cc" \
 AR_aarch64_unknown_linux_gnu=/opt/homebrew/opt/llvm/bin/llvm-ar \
 ZIG_GLOBAL_CACHE_DIR=/tmp/task5-zig-global ZIG_LOCAL_CACHE_DIR=/tmp/task5-zig-local \
 cargo check --locked --offline -j2 -p harness-codemode --lib \
 --target aarch64-unknown-linux-gnu
```

Both compile checks pass, including the final minimum-diagnostic change. Rust1.91.0 was installed normally with its minimal profile. Linux headers were supplied by official checksum-verified Zig0.17.0; its provenance is preserved in the earlier canonical evidence. No Linux runtime/container was available or started.

Final guest:1,239,740bytes, SHA2564cff1b7bad313e1ebac5026c8b5d9cfe2b466c4bc1f4ba5bc80e35de5af8776a. Imports are exactly env.__rquickjs_host_now_us and harness.tool_call. Main52runtimecases plus2media-boundary cases pass; the 2MiB fixture validates a PNG-signature byte payload, not complete image decoding. A nativeShutDown error remains fatal; full runtime shutdown during host await is not separately exercised.

The final aggregate log is full-workspace-tests-min-diagnostic-final.log. Earlier failures, a tooling-interrupted aggregate recapture and the smaller fuel budget's failed media test are retained separately. Accepted summary.json identifies the final results without combining overlapping test counts.
