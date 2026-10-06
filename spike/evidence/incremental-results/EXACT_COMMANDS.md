# Final incremental-result validation

Tested source: `f6ab1e4971791f16dfab0df1f0c6d05308afaf90`, tree
`f50eb7b90b38a91a9ef78474deefe19b5ff4c1bd`. Final packaging changes only
repository documentation/evidence. Builds were serial, two jobs, locked and offline.
`mise` was not available, so Cargo was used directly. Localhost provider mocks required
sandbox permission. No live provider or production service was called.

```sh
unset DOCS_RS HEGEL_C_LIB_DIR OPENAI_API_KEY ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN
export CARGO_TARGET_DIR=/tmp/harness-wasm-spike-target
export CARGO_BUILD_JOBS=2 CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0
export HARNESS_CODE_GUEST="$PWD/spike/artifacts/harness_async_guest.wasm"
export HARNESS_SPIKE_EVIDENCE="$PWD/spike/evidence/incremental-results/runtime"
mkdir -p "$HARNESS_SPIKE_EVIDENCE"

cargo +stable test --locked --offline -j2 -p harness-core \
  --test incremental_results -- --test-threads=2 --nocapture
cargo +stable test --locked --offline -j2 -p harness-core -p harness-policies \
  -p harness-anthropic -p harness-openai --all-targets -- --test-threads=2
cargo +stable clippy --locked --offline -j2 --workspace --all-targets -- -D warnings
cargo +stable test --locked --offline -j2 --workspace --all-targets \
  -- --test-threads=2 --nocapture
cargo +stable test --locked --offline -j2 --workspace --doc
RUSTDOCFLAGS='-D warnings' cargo +stable doc --locked --offline -j2 --workspace --no-deps
cargo +nightly fmt --all -- --check
git diff --check d9a7c453b44bd53da9a42292aff54720b48ee590
```

The 11-case focused and 321-test affected runs preceded the final code-mode test-fixture
adaptation. Their runtime implementation is identical to the final full-suite source.
The 483-test full workspace, strict Clippy, two doc tests, warning-free rustdoc and formatting
checks cover the final source. The pinned guest is unchanged; no guest compilation, Linux
runtime execution or new cross-platform/MSRV validation was performed for this follow-up.

Historical attempt logs are retained and mapped in summary.json. Only trailing EOF blank
lines were removed for clean diff packaging; no substantive output was altered.

Generated declaration comments had trailing horizontal whitespace. The packaged .d.ts removes
that whitespace only; runtime/declaration-packaging.json records both hashes and the historical
commit preserving the raw output. The declaration generator and tested source are unchanged.
