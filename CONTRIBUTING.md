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
mise run postgres # test the PostgreSQL journal against a throwaway container
mise run prove    # translate harness-kernel to Lean and check the proofs about it
```

## Gates

CI runs `mise run ci` on every pull request; run it before you push. Its code mode tests need `tsc`
on the `PATH`.

Every behaviour change comes with a test that fails without it. Tests run offline: use
`harness-testing`'s scripted provider or a local mock server, never a real API. Doctests are the
exception: `harness-testing` is not published, so a doctest that needs a provider defines its own
or takes one as a parameter. Tests of
`crates/harness-gemini` in `tests/live.rs` and `tests/live_agents.rs` call the real APIs and are
ignored. After a change to what that crate sends or reads, run them with `GEMINI_API_KEY` and
`ANTHROPIC_API_KEY` set: `cargo test -p harness-gemini --test live --test live_agents -- --ignored`.

After a change to how a journal opens, writes or syncs its files, also run `mise run power-loss`. It
works out what a power loss could leave of the files after each system call and opens that. It needs
`strace`, so Linux, and is not part of `ci`.

After a change to `crates/harness-journal-postgres`, run `mise run postgres`. It starts a PostgreSQL
container on a free local port, runs the tests that need a server, which `mise run ci` skips, and
removes the container. It needs Docker, unless `HARNESS_POSTGRES_URL` names a database to use
instead, as a role that may create schemas and databases. `HARNESS_POSTGRES_IMAGE` chooses another
image than `postgres:18`.

## The proofs

[`proofs`](proofs/README.md) holds Lean proofs about `crates/harness-kernel`. After changing that
crate, run `mise run prove --update`, which rewrites the checked-in translation and builds the
proofs, and commit the translation with the change. If a proof no longer builds, either the change
breaks a rule or the proof needs to follow it.

`mise run ci` does not include the proofs, so you can work on the rest without Lean. CI checks them
in a job of its own with `mise run prove`, which also fails if the translation is out of date. It
runs on x86_64 Linux, needs `zstd` and rustup, and downloads the pinned Lean, Aeneas and Mathlib
files on its first run: about 8 GB on disk, in `~/.cache/harness-prove` unless
`HARNESS_PROVE_CACHE` names another directory.

## Where a change belongs

[`docs/spec.md`](docs/spec.md) says what each layer holds, which guarantees core enforces, and how
to decide where a change goes. Read it before a non-trivial change.
[`docs/decisions.md`](docs/decisions.md) lists changes already considered and not made, with the
reason for each.

## Comments

[`docs/code-comments.md`](docs/code-comments.md) sets the rules for comments and doc comments.

## The code mode guest

`crates/harness-codemode/guest.wasm` is built from [`guest`](crates/harness-codemode/guest), a
workspace of its own. After changing the guest, rebuild it with `mise run build-guest`, which
fetches the Clang it needs. The checked-in build comes from x86_64 Linux; other hosts produce
different bytes, so CI's `guest` job rebuilds it and fails if the result differs. Dispatched by hand
on a branch, it commits the result there instead.

## License

Unless you state otherwise, any contribution you submit for inclusion is dual-licensed as
`MIT OR Apache-2.0`, as in [`README.md`](README.md#license), without additional terms or
conditions.
