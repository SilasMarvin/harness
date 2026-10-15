# harness-anthropic

A [harness](https://github.com/SilasMarvin/harness) provider for the Anthropic Messages API and
Anthropic-compatible APIs. `AnthropicBuilder::from_env` reads `ANTHROPIC_API_KEY` (or
`ANTHROPIC_AUTH_TOKEN`) and `ANTHROPIC_BASE_URL`. The provider never retries; layer
`harness_middleware::Retry` for that.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at
your option.

[apache]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-APACHE
[mit]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-MIT
