//! A harness-core provider for the Gemini Interactions API.
//!
//! The provider sends each request once and never retries: a failure, retryable or not, is
//! returned as is. Layer `harness_middleware::Retry` to retry.
//!
//! ```no_run
//! # fn main() -> Result<(), harness_gemini::BuildError> {
//! use std::sync::Arc;
//!
//! use harness_gemini::GeminiBuilder;
//!
//! // Reads GEMINI_API_KEY.
//! let provider = Arc::new(GeminiBuilder::from_env()?.model("your-model-id").build()?);
//! # Ok(())
//! # }
//! ```

mod error;
mod input;
mod streaming;
mod wire;

use futures::stream::BoxStream;
use futures::stream::StreamExt;
use harness_core::Effort;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderEvent;
use harness_core::StopReason;
use harness_core::ToolChoice;
use harness_core::Usage;
use harness_provider_http::stream_reply;
use reqwest::Client;
use serde_json::Map;
use serde_json::Value;

use crate::error::classify;
use crate::error::is_blocked;
use crate::streaming::Reply;
use crate::wire::AllowedTools;
use crate::wire::GenerationConfig;

const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// A [`Provider`] for the Gemini [Interactions API][api]. Build one with [`Gemini::builder`] or
/// [`GeminiBuilder::from_env`].
///
/// Requests ask the API to store nothing (`"store": false`) and hold the whole history.
///
/// # Settings
///
/// Of [`ModelParams`], `temperature`, `stop_sequences`, `tool_choice` and `effort` (as
/// `thinking_level`) are sent in the request's `generation_config`, and so is the builder's
/// [`max_tokens`](GeminiBuilder::max_tokens). An `extra` entry `generation_config` adds fields
/// there, such as `thinking_summaries`, and each other `extra` entry is a top-level request field.
/// One that names a field the provider already sets fails the call as unsupported.
///
/// The API has no effort `Max` and cannot turn thinking off, so that effort and `disable_thinking`
/// are unsupported. It answers an effort its model does not have with a 400, which fails the call.
/// Some models ignore `temperature`.
///
/// # Reasoning
///
/// A thought becomes a [`Thinking`](harness_core::Thinking) block of the API [`Gemini::API`],
/// with what `thinking_summaries` asks for as its text. The API requires the ones of the turn in
/// progress, the messages after the last user message, to be sent back. Its signatures cover
/// nothing that came before a thought, so
/// [`without_bound_thinking`](harness_core::without_bound_thinking) keeps the block.
///
/// Reasoning marked as another API's, or as none's, is left out, and so is a message that held
/// nothing else.
///
/// The API refuses a request in which a call since the last user message has no thought, as one
/// that another provider's model made has none. So that a conversation can move here at any point,
/// also between the result of such a call and the next reply, the request then says "Continue from
/// here." as the user after the result, unless a user or system message there is sent as the
/// user's anyway. Only the request does: the history does not hold it. Later requests say it in the
/// same place.
///
/// # System messages
///
/// The system messages at the start of the history are sent as the request's `system_instruction`.
/// Later ones between two replies are sent together as one `system_input` step, directly before the
/// user messages between the same replies. The API takes it nowhere else: with no user message
/// there, or with a tool result there, they are sent where they are, as user messages. Models that
/// take no such step get them all in `system_instruction`;
/// [`GeminiBuilder::system_messages_in_place`] says which those are.
///
/// # Images and documents
///
/// A user message and a tool result, failed or not, take an [`Image`](harness_core::Image) and a
/// [`Document`](harness_core::Document), each inline, at a URL, or in a file uploaded to the API
/// (of [`Gemini::API`], with the file's `uri` as its id). A URL whose server does not say what it
/// holds needs a [media type](harness_core::Source::typed_url). The API has no place for a
/// document's title, so it is not sent: where the model should know a file by its name, say it in a
/// text block.
///
/// # Tools
///
/// Schemas are sent as they are. The API ignores the parts of JSON Schema it does not know, so a
/// tool has to check its input itself.
///
/// A reply has [`ToolUse`](harness_core::ToolUse) blocks only if the model finished it, since the
/// last call of one that was cut off may lack arguments. Finished arguments that are not a JSON
/// object, or hold an integer that 64 bits do not, are kept as a string of the text the model
/// wrote, and sent back as `{"raw_arguments": "<text>"}`.
///
/// # Replies
///
/// An answer that a policy of Google's blocks, before it began or part way, is a reply that stopped
/// with [`Refusal`](StopReason::Refusal), holding the text until then. A reply that hit a stop
/// sequence reports [`EndTurn`](StopReason::EndTurn), since the API does not tell the two apart. A
/// response that ends before the API's `interaction.completed` event fails the call with a
/// retryable error, and so does an interaction that the API gives up on, as when the model writes a
/// call that cannot be parsed. Output the provider has no block for, such as images or citations,
/// fails the call as unsupported.
///
/// [`Usage`] counts thoughts as output. The API does not report the tokens it writes to its cache.
///
/// [api]: https://ai.google.dev/gemini-api/docs/interactions
#[derive(Clone)]
pub struct Gemini {
    client: Client,
    base_url: String,
    api_key: String,
    model: String,
    max_tokens: Option<u64>,
    system_in_place: bool,
}

impl std::fmt::Debug for Gemini {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gemini")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("system_in_place", &self.system_in_place)
            .finish_non_exhaustive()
    }
}

impl Gemini {
    /// The name of the API in [`Source::file`](harness_core::Source::file), for files uploaded to
    /// it, and in [`Thinking::api`](harness_core::Thinking::api).
    pub const API: &str = "gemini";

    /// A builder with nothing set.
    pub fn builder() -> GeminiBuilder {
        GeminiBuilder::default()
    }

    pub(crate) fn build_wire(&self, req: &ModelRequest) -> Result<wire::Request, ProviderError> {
        let (system_instruction, input) = input::steps(&req.messages, self.system_in_place)?;
        let tools: Vec<_> = req
            .tools
            .iter()
            .map(|tool| wire::Tool {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.input_schema.clone(),
            })
            .collect();
        let mut extra = req.params.extra.clone();
        let config = extra.remove("generation_config");
        if let Some(key) = extra.keys().find(|k| wire::Request::FIELDS.contains(&k.as_str())) {
            return Err(set_twice(key));
        }
        let mut generation_config = self.generation_config(&req.params, config)?;
        // A request without tools has no use for being told to call none.
        if tools.is_empty() && req.params.tool_choice == ToolChoice::None {
            generation_config.tool_choice = None;
        }
        Ok(wire::Request {
            model: self.model.clone(),
            system_instruction,
            input,
            tools,
            generation_config,
            store: false,
            stream: true,
            extra,
        })
    }

    /// What `params` ask for, with `extra` beside it.
    fn generation_config(
        &self,
        params: &ModelParams,
        extra: Option<Value>,
    ) -> Result<GenerationConfig, ProviderError> {
        let extra = match extra {
            None => Map::new(),
            Some(Value::Object(extra)) => extra,
            Some(_) => {
                return Err(ProviderError::unsupported(
                    "the ModelParams::extra key `generation_config` is not an object",
                ));
            }
        };
        // JSON has no infinities or NaN; serde_json would write them as `null`.
        if let Some(temperature) = params.temperature.filter(|t| !t.is_finite()) {
            return Err(ProviderError::unsupported(format!(
                "ModelParams::temperature is {temperature}"
            )));
        }
        if params.disable_thinking {
            return Err(ProviderError::unsupported("Gemini cannot turn a model's thinking off"));
        }
        if params.effort == Some(Effort::Max) {
            return Err(ProviderError::unsupported("Gemini has no effort `max`"));
        }
        let config = GenerationConfig {
            temperature: params.temperature,
            stop_sequences: params.stop_sequences.clone(),
            tool_choice: wire_tool_choice(&params.tool_choice),
            max_output_tokens: self.max_tokens,
            thinking_level: params.effort.map(Effort::as_str),
            extra,
        };
        let set = [
            ("temperature", config.temperature.is_some()),
            ("stop_sequences", !config.stop_sequences.is_empty()),
            ("tool_choice", config.tool_choice.is_some()),
            ("max_output_tokens", config.max_output_tokens.is_some()),
            ("thinking_level", config.thinking_level.is_some()),
        ];
        match set.iter().find(|(key, set)| *set && config.extra.contains_key(*key)) {
            Some((key, _)) => Err(set_twice(&format!("generation_config.{key}"))),
            None => Ok(config),
        }
    }
}

fn set_twice(key: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "ModelParams::extra sets `{key}`, which the Gemini provider sets itself"
    ))
}

/// `None` for [`ToolChoice::Auto`], the API's default.
fn wire_tool_choice(choice: &ToolChoice) -> Option<wire::ToolChoice> {
    Some(match choice {
        ToolChoice::Auto => return None,
        ToolChoice::Required => wire::ToolChoice::Any,
        ToolChoice::None => wire::ToolChoice::None,
        ToolChoice::Named(name) => wire::ToolChoice::Allowed {
            allowed_tools: AllowedTools { mode: "any", tools: vec![name.clone()] },
        },
    })
}

/// Why a [`GeminiBuilder`] could not build a provider.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// No API key was set.
    #[error("no API key: call `api_key` or set GEMINI_API_KEY")]
    MissingCredential,
    /// No model was set.
    #[error("no model: call `model`")]
    MissingModel,
    /// An environment variable read by `from_env` is not valid unicode.
    #[error("environment variable {0} is not valid unicode")]
    InvalidEnv(&'static str),
    /// The default HTTP client could not be built.
    #[error("building the HTTP client failed: {0}")]
    HttpClient(#[source] reqwest::Error),
}

/// Configures a [`Gemini`] provider. An API key and a model are required.
#[derive(Default)]
pub struct GeminiBuilder {
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    max_tokens: Option<u64>,
    system_in_place: Option<bool>,
    http_client: Option<Client>,
}

impl GeminiBuilder {
    /// A builder with the API key that `GEMINI_API_KEY` holds. An unset or empty variable is left
    /// unconfigured. The model is never read from the environment; set it with
    /// [`model`](Self::model).
    pub fn from_env() -> Result<Self, BuildError> {
        Self::from_vars(|name| match std::env::var(name) {
            Ok(v) => Ok(Some(v)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(BuildError::InvalidEnv(name)),
        })
    }

    fn from_vars(
        var: impl Fn(&'static str) -> Result<Option<String>, BuildError>,
    ) -> Result<Self, BuildError> {
        let api_key = var("GEMINI_API_KEY")?.filter(|v| !v.is_empty());
        Ok(Self { api_key, ..Self::default() })
    }

    /// The key sent as `x-goog-api-key`.
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// The API root; `/v1beta/interactions` is appended. Defaults to
    /// `https://generativelanguage.googleapis.com`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// The model every request is sent to. Required.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The `max_output_tokens` every request sends: the most tokens a reply may hold, thoughts
    /// included. Without it, requests send none and the API's limit applies. Above 65,536, the API
    /// may ask for a long reply to be continued in another request, which fails the call as
    /// unsupported.
    pub fn max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Whether a system message after the first other message is sent among the messages, instead
    /// of in the request's `system_instruction` with the ones at the start; see
    /// [`Gemini`](Gemini#system-messages).
    ///
    /// By default the name of the model decides: Gemini Helium and the Gemini 4 models Carbon, Neon
    /// and Hydrogen take such messages, and any other name is taken for a model that does not. In
    /// the `system_instruction`, a new system message changes what the prompt cache holds the
    /// conversation under.
    pub fn system_messages_in_place(mut self, in_place: bool) -> Self {
        self.system_in_place = Some(in_place);
        self
    }

    /// Send requests with `client` instead of the default one, which follows no redirects and sets
    /// no connect, read or total timeout, so a stalled connection or stream waits indefinitely.
    ///
    /// How `client` behaves is the caller's to configure. Unless it is built with
    /// [`Policy::none`](reqwest::redirect::Policy::none), it follows redirects, which can send
    /// the prompt and the API key to another host.
    pub fn http_client(mut self, client: Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// The configured provider. Fails without an API key or a model, or if the default
    /// HTTP client cannot be built.
    pub fn build(self) -> Result<Gemini, BuildError> {
        let api_key = self.api_key.ok_or(BuildError::MissingCredential)?;
        let model = self.model.ok_or(BuildError::MissingModel)?;
        let client = match self.http_client {
            Some(client) => client,
            None => harness_provider_http::client().map_err(BuildError::HttpClient)?,
        };
        Ok(Gemini {
            client,
            base_url: self.base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            api_key,
            system_in_place: self.system_in_place.unwrap_or_else(|| takes_system_input(&model)),
            model,
            max_tokens: self.max_tokens,
        })
    }
}

/// Whether the model named `model` takes a `system_input` step.
fn takes_system_input(model: &str) -> bool {
    let name = model.rsplit('/').next().unwrap_or(model);
    ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen", "gemini-helium"]
        .iter()
        .any(|taker| name.starts_with(taker))
}

impl Provider for Gemini {
    fn model(&self) -> &str {
        &self.model
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let wire = match self.build_wire(&request) {
            Ok(w) => w,
            Err(e) => return futures::stream::once(async { ProviderEvent::Error(e) }).boxed(),
        };
        let url = format!("{}/v1beta/interactions", self.base_url.trim_end_matches('/'));
        let request = self.client.post(&url).header("x-goog-api-key", &self.api_key).json(&wire);
        stream_reply(request, Reply::default(), classify).map(blocked_as_refusal).boxed()
    }
}

/// `event`, or the empty reply it stands for if it is the error of a request that a policy blocked.
fn blocked_as_refusal(event: ProviderEvent) -> ProviderEvent {
    match event {
        ProviderEvent::Error(error) if error.code().is_some_and(is_blocked) => {
            ProviderEvent::Done {
                content: Vec::new(),
                stop: StopReason::Refusal,
                usage: Usage::default(),
            }
        }
        event => event,
    }
}

#[cfg(test)]
mod properties;
#[cfg(test)]
mod tests;
