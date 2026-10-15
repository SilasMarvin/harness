# Contributing

## Setup

The toolchain and tasks are managed by [mise](https://mise.jdx.dev). `mise install` installs the
stable Rust that [`rust-toolchain.toml`](rust-toolchain.toml) pins. Formatting uses nightly-only
rustfmt options, so it also needs the nightly that `RUSTFMT_TOOLCHAIN` in
[`mise/config.toml`](mise/config.toml) names:

```sh
mise exec -- bash -c 'rustup toolchain install "$RUSTFMT_TOOLCHAIN" --component rustfmt'
```

```sh
mise run format   # rustfmt, for the workspace and the code mode guest
mise run check    # cargo check for the workspace
mise run test     # cargo test for the workspace, then the doctests
mise run lint     # rustfmt --check, clippy and rustdoc, warnings denied
mise run ci       # lint, test, and the code mode tests that need tsc on the PATH
```

## Gates

CI runs `mise run ci`, and a change passes it.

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
