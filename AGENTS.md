# Agents

Before a non-trivial change, read [`CONTRIBUTING.md`](CONTRIBUTING.md) (setup, tasks, gates),
[`docs/spec.md`](docs/spec.md) (where a change belongs) and
[`docs/code-comments.md`](docs/code-comments.md) (what a comment may say). They override ad-hoc
judgement.

Run `mise run ci` before you finish; it runs every gate CI runs but the proofs, which
`mise run prove` checks after a change to `crates/harness-kernel`. Format with `mise run format`:
`mise fmt` is mise's own command and formats mise's config instead.
