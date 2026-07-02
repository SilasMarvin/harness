# Agents

This file is the entry point for AI agents working in this repo.

## Toolchain: mise

Toolchain and tasks are managed by [mise](https://mise.jdx.dev). Use it instead of calling `cargo` directly when possible.

```
mise test    # cargo test for the workspace
mise check   # cargo check for the workspace
mise format  # cargo +nightly fmt --all  (uses nightly for unstable rustfmt options)
```

Note: `mise fmt` is a built-in subcommand (formats `mise.toml`) and shadows
any user task of the same name, so the rustfmt task is exposed as `mise format`.

Config lives in [`mise/config.toml`](./mise/config.toml); per-crate task overrides live in [`mise/tasks/`](./mise/tasks).

## Docs to read first

- [`docs/development-principles.md`](./docs/development-principles.md) — default decision framework. Optimize for the ideal future state, not existing patterns.
- [`docs/code-comments.md`](./docs/code-comments.md) — comments only exist to make code easier to understand. No TODOs, no restating the code, no referring to plans or callsites.

Read these before making non-trivial changes. They override ad-hoc judgement.

