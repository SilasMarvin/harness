# harness-core

The runtime of [harness](https://github.com/SilasMarvin/harness), a Rust library for building LLM
agents. A `Harness` spawns agents, runs their model and tool calls through middleware, journals
every message so an agent can be resumed after a crash, and routes messages between agents in one
process. Providers, policies, tools, middleware and journals are traits; the other `harness-*`
crates implement the ones most programs want.

The [repository README](https://github.com/SilasMarvin/harness#readme) has a quickstart, and
[`docs/spec.md`](https://github.com/SilasMarvin/harness/blob/main/docs/spec.md) states what the
runtime guarantees.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at
your option.

[apache]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-APACHE
[mit]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-MIT
