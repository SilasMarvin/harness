# harness-codemode

A tool for harness-core that runs model-written JavaScript over other tools, in QuickJS on
WebAssembly.

The guide is the crate documentation, at <https://docs.rs/harness-codemode> or, in a checkout of
<https://github.com/SilasMarvin/harness>, from `cargo doc --open -p harness-codemode`.

`guest.wasm` contains QuickJS-NG, rquickjs, wasi-libc and other third-party code, whose notices
are in `THIRD_PARTY_NOTICES`.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at
your option.

[apache]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-APACHE
[mit]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-MIT
