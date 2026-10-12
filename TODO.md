# To do

- Build the code-mode guest (`mise run build-guest`) in CI and commit the result, instead of
  committing `crates/harness-codemode/guest.wasm` by hand. Today nothing checks that the binary
  matches `guests/codemode`.
- Run `cargo test -p harness-codemode --test declarations -- --ignored` in CI with `tsc` on
  `PATH`. Those tests check that the TypeScript code mode declares its tools with compiles; they
  are ignored by default because they need Node.
