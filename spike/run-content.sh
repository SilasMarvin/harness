#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target-content-spike}"
export CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-clang}"
unset DOCS_RS HEGEL_C_LIB_DIR OPENAI_API_KEY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
cargo build --locked --offline -j 2 --manifest-path spike/guest/Cargo.toml --release --target wasm32-unknown-unknown
mkdir -p spike/artifacts spike/evidence/readiness-final
cp "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/harness_content_guest.wasm" spike/artifacts/harness_content_guest.wasm
export HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_content_guest.wasm"
export HARNESS_SPIKE_EVIDENCE="$PWD/spike/evidence/readiness-final"
cargo test --locked --offline -j 2 --workspace --all-targets
cargo test --locked --offline -j 2 --workspace --doc
