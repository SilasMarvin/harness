# harness-openai

A [harness](https://github.com/SilasMarvin/harness) provider for the OpenAI Chat Completions API and
compatible APIs. `OpenAIBuilder::from_env` reads `OPENAI_API_KEY` and `OPENAI_BASE_URL`. The
provider never retries; layer `harness_middleware::Retry` for that.

## License

Licensed under either of the [Apache License, Version 2.0][apache] or the [MIT license][mit], at
your option.

[apache]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-APACHE
[mit]: https://github.com/SilasMarvin/harness/blob/main/LICENSE-MIT
