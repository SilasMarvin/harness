# harness-journal-jsonl

A durable [harness](https://github.com/SilasMarvin/harness) journal that appends one JSON record per
line to a file, `fsync`ed before each append returns, so agents can be resumed after a crash.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at
your option.

[apache]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-APACHE
[mit]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-MIT
