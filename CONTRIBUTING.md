# Contributing

## Setup

The toolchain and tasks are managed by [mise](https://mise.jdx.dev). `mise install` installs the
pinned Rust (1.99.0). Formatting uses nightly-only rustfmt options, so it also needs
`rustup toolchain install nightly-2026-10-12 --component rustfmt`.

```sh
mise test     # cargo test for the workspace, then the doctests
mise check    # cargo check for the workspace
mise format   # rustfmt with nightly-2026-10-12, for the workspace and the code mode guest
```

## Gates

CI runs these, and a change passes all of them:

```sh
cargo +nightly-2026-10-12 fmt --all --check
cargo +nightly-2026-10-12 fmt --manifest-path crates/harness-codemode/guest/Cargo.toml --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo test -p harness-codemode -- --ignored   # needs tsc on the PATH
```

Every behaviour change comes with a test that fails without it. Tests run offline: use
`harness-testing`'s scripted provider or a local mock server, never a real API.

## Where a change belongs

[`docs/spec.md`](docs/spec.md) says what each layer holds, which guarantees core enforces, and how
to decide where a change goes. Read it before a non-trivial change.

## Comments

[`docs/code-comments.md`](docs/code-comments.md) sets the rules. A comment exists only to make the
code easier to understand: it says what the code does and its contract, about the code it is next
to, as the code is now. No TODOs (open work goes in [`TODO.md`](TODO.md)), no restating the code,
and no references to plans, history or callsites.

## The code mode guest

`crates/harness-codemode/guest.wasm` is built from [`guest`](crates/harness-codemode/guest) with
`mise run build-guest`. The checked-in build comes from x86_64 Linux; other hosts produce
different bytes, so CI's `guest` job rebuilds it and commits the result when it changes.

## License

Unless you state otherwise, any contribution you submit for inclusion is dual-licensed as
`MIT OR Apache-2.0`, as in [`README.md`](README.md#license), without additional terms or
conditions.
