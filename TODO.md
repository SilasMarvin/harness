# To do

- Build the code-mode guest (`mise run build-guest`) in CI and commit the result, instead of
  committing `crates/harness-codemode/guest.wasm` by hand. Today nothing checks that the binary
  matches `guests/codemode`.
