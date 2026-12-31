//! A harness-core provider for the OpenAI Chat Completions API and compatible APIs.
//!
//! The provider sends each request once and never retries: a failure, retryable or not, is
//! returned as is. Layer `harness_middleware::Retry` to retry.
//!
//! ```no_run
//! # fn main() -> Result<(), harness_openai::BuildError> {
//! use std::sync::Arc;
//!
//! use harness_openai::OpenAIBuilder;
//!
//! // Reads OPENAI_API_KEY and OPENAI_BASE_URL.
//! let provider = Arc::new(OpenAIBuilder::from_env()?.model("your-model-id").build()?);
//! # Ok(())
//! # }
//! ```

mod streaming;
mod wire;

use futures::stream::BoxStream;
use futures::stream::StreamExt;
use harness_core::Block;
use harness_core::Effort;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::Source;
use harness_core::ToolChoice;
use harness_provider_http::stream_reply;
use harness_provider_http::tool_input_object;
use harness_provider_http::unsupported_source;
use harness_provider_http::without_foreign_reasoning;
use reqwest::Client;
use serde_json::Map;
use serde_json::Value;

use crate::streaming::Reply;
use crate::streaming::error_kind;
use crate::streaming::with_code;
use crate::wire::AssistantContent;
use crate::wire::ContentPart;
use crate::wire::FileRef;
use crate::wire::ImageUrlRef;
use crate::wire::Mode;
use crate::wire::Named;
use crate::wire::NamedFunction;
use crate::wire::NamedKind;
use crate::wire::StreamOptions;
use crate::wire::ToolCall;
use crate::wire::ToolCallFunction;
use crate::wire::ToolCallKind;
use crate::wire::ToolChoice as WireToolChoice;
use crate::wire::ToolContent;
use crate::wire::ToolFunction;
use crate::wire::ToolKind;

/// What errors call the API.
const NAME: &str = "OpenAI Chat Completions";

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// A [`Provider`] for the OpenAI Chat Completions API. Build one with [`OpenAI::builder`] or
/// [`OpenAIBuilder::from_env`].
///
/// Tool results with `is_error` set are sent prefixed `"Error: "`, since the API has no error
/// flag. Reasoning streamed as `reasoning_content` or `reasoning`, which compatible servers send,
/// becomes a [`Thinking`](Block::Thinking) block and is sent back as `reasoning_content`, or in the
/// field that [`reasoning_field`](OpenAIBuilder::reasoning_field) names. Reasoning marked as
/// [another API's](harness_core::Thinking::api) is left out, and so is a message that held nothing
/// else; any other signed or redacted thinking is unsupported. For a server that rejects reasoning
/// in its input, drop `Thinking` blocks from requests with `harness_middleware::LowerBlocks`.
///
/// An assistant message is sent as its reasoning, its other content and its tool calls, in that
/// order, which is the only order the API has; one with only reasoning is sent with empty content.
/// An image or a document in one is unsupported. A message with no blocks is left out, whatever its
/// role. The text blocks of a tool result are sent as one string, joined with line feeds. The API
/// takes no images in a tool result, so one is unsupported unless
/// [`tool_result_images`](OpenAIBuilder::tool_result_images) is set, and a document there always
/// is.
///
/// An [`Image`](Block::Image) is sent inline or as its URL. A [`Document`](Block::Document) is a
/// PDF, sent inline, under its title or as `document.pdf`, or as a file uploaded to the API
/// ([`OpenAI::FILES`]). Other sources are unsupported.
///
/// A reply has [`ToolUse`](Block::ToolUse) blocks only if the model finished it: one that stopped
/// for any reason but `EndTurn` or `ToolUse`, such as the output token limit, has none, since its
/// last call may lack arguments. Finished arguments that are not a JSON object, or hold an integer
/// that 64 bits do not, are kept as a string of the text the model wrote, and sent back as
/// `{"raw_arguments": "<text>"}`, since some compatible servers take only an object. A response
/// that ends before `data: [DONE]` fails the call with a retryable error. Output the provider has
/// no block for, such as audio or citations, fails the call as unsupported.
///
/// Every [`ModelParams`] field is sent (`stop_sequences` as `stop`, `disable_thinking` as
/// `"reasoning_effort": "none"`, `effort` as `reasoning_effort`, each `extra` entry as a top-level
/// request field), and the builder's [`max_tokens`](OpenAIBuilder::max_tokens) as
/// `max_completion_tokens`. An `extra` key naming a field the provider already sets fails the call
/// as unsupported.
#[derive(Clone)]
pub struct OpenAI {
    client: Client,
    base_url: String,
    api_key: String,
    model: String,
    max_tokens: Option<u64>,
    include_usage: bool,
    tool_result_images: bool,
    reasoning_field: ReasoningField,
}

/// The field of an assistant message that reasoning is sent back in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReasoningField {
    /// `reasoning_content`.
    #[default]
    ReasoningContent,
    /// `reasoning`.
    Reasoning,
}

impl std::fmt::Debug for OpenAI {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAI")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("include_usage", &self.include_usage)
            .field("tool_result_images", &self.tool_result_images)
            .field("reasoning_field", &self.reasoning_field)
            .finish_non_exhaustive()
    }
}

impl OpenAI {
    /// The name of the API in [`Source::file`], for files uploaded to it, and in
    /// [`Thinking::api`](harness_core::Thinking::api).
    pub const FILES: &str = "openai";

    /// A builder with nothing set.
    pub fn builder() -> OpenAIBuilder {
        OpenAIBuilder::default()
    }

    pub(crate) fn build_wire(&self, req: &ModelRequest) -> Result<wire::Request, ProviderError> {
        check_temperature(&req.params)?;
        let mut messages: Vec<wire::Message> = Vec::with_capacity(req.messages.len());
        for m in &without_foreign_reasoning(&req.messages, Self::FILES) {
            messages.extend(self.message_to_wire(m)?);
        }
        let tools: Vec<wire::Tool> = req
            .tools
            .iter()
            .map(|t| wire::Tool {
                kind: ToolKind::Function,
                function: ToolFunction {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters: t.input_schema.clone(),
                },
            })
            .collect();
        // The API takes none in a request without tools, where it says nothing.
        let tool_choice = wire_tool_choice(&req.params.tool_choice)
            .filter(|_| !tools.is_empty() || req.params.tool_choice != ToolChoice::None);
        Ok(wire::Request {
            model: self.model.clone(),
            messages,
            tools,
            stream: true,
            stream_options: self.include_usage.then_some(StreamOptions { include_usage: true }),
            temperature: req.params.temperature,
            max_completion_tokens: self.max_tokens,
            tool_choice,
            stop: req.params.stop_sequences.clone(),
            extra: extra_fields(&req.params)?,
        })
    }

    /// Convert one harness `Message` into OpenAI messages.
    ///
    /// A tool message flattens to one OpenAI tool message per `ToolResult` block (OpenAI requires
    /// one tool message per `tool_call_id`). A message with no blocks maps to none, since
    /// OpenAI requires content or tool calls. Every other message maps to a single OpenAI
    /// message.
    fn message_to_wire(&self, m: &Message) -> Result<Vec<wire::Message>, ProviderError> {
        match m.role {
            _ if m.content.is_empty() => Ok(vec![]),
            Role::Tool => {
                m.content.iter().map(|b| tool_result_to_wire(b, self.tool_result_images)).collect()
            }
            Role::System => Ok(vec![wire::Message::System { content: text_parts(m, "system")? }]),
            Role::User => Ok(vec![wire::Message::User { content: content_parts(m, "user")? }]),
            Role::Assistant => {
                let mut parts: Vec<ContentPart> = Vec::new();
                let mut reasoning: Option<String> = None;
                let mut tool_calls: Vec<ToolCall> = Vec::new();
                for b in &m.content {
                    match b {
                        Block::Thinking(th) => {
                            // The wire has nowhere to carry a signature.
                            if th.signature.is_some() {
                                return Err(ProviderError::unsupported(
                                    "OpenAI Chat Completions cannot represent a signed `thinking` \
                                 block",
                                ));
                            }
                            reasoning.get_or_insert_default().push_str(&th.text);
                        }
                        Block::ToolUse(tu) => tool_calls.push(ToolCall {
                            id: tu.id.clone(),
                            kind: ToolCallKind::Function,
                            function: ToolCallFunction {
                                name: tu.name.clone(),
                                arguments: tool_input_object(&tu.input).to_string(),
                            },
                        }),
                        // The API's assistant messages hold text only.
                        Block::Image(_) | Block::Document(_) => {
                            return Err(unsupported(b, "assistant"));
                        }
                        Block::Text(_)
                        | Block::Json(_)
                        | Block::ToolResult(_)
                        | Block::RedactedThinking(_)
                        | Block::Custom(_) => parts.push(content_part(b, "assistant")?),
                    }
                }
                let content = match (parts.is_empty(), tool_calls.is_empty()) {
                    (false, _) => AssistantContent::Parts(parts),
                    (true, false) => AssistantContent::Null,
                    (true, true) => AssistantContent::Text(String::new()),
                };
                let (reasoning_content, reasoning) = match self.reasoning_field {
                    ReasoningField::ReasoningContent => (reasoning, None),
                    ReasoningField::Reasoning => (None, reasoning),
                };
                Ok(vec![wire::Message::Assistant {
                    content,
                    reasoning_content,
                    reasoning,
                    tool_calls,
                }])
            }
        }
    }
}

/// JSON has no infinities or NaN; serde_json would write them as `null`.
fn check_temperature(params: &ModelParams) -> Result<(), ProviderError> {
    match params.temperature {
        Some(t) if !t.is_finite() => {
            Err(ProviderError::unsupported(format!("ModelParams::temperature is {t}")))
        }
        _ => Ok(()),
    }
}

fn extra_fields(params: &ModelParams) -> Result<Map<String, Value>, ProviderError> {
    let mut extra = params.extra.clone();
    if let Some(key) = extra.keys().find(|k| wire::Request::FIELDS.contains(&k.as_str())) {
        return Err(ProviderError::unsupported(format!(
            "ModelParams::extra key `{key}` names a field the OpenAI provider sets itself"
        )));
    }
    let set = [
        (params.disable_thinking.then_some("none"), "disable_thinking"),
        (params.effort.map(Effort::as_str), "effort"),
    ];
    for (level, param) in set {
        if let Some(level) = level
            && extra.insert("reasoning_effort".into(), level.into()).is_some()
        {
            return Err(ProviderError::unsupported(format!(
                "ModelParams::{param} and another of the ModelParams both set `reasoning_effort`"
            )));
        }
    }
    Ok(extra)
}

/// Why an [`OpenAIBuilder`] could not build a provider.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// No API key was set.
    #[error("no API key: call `api_key` or set OPENAI_API_KEY")]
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

/// Configures an [`OpenAI`] provider. An API key and a model are required.
#[derive(Default)]
pub struct OpenAIBuilder {
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    max_tokens: Option<u64>,
    include_usage: Option<bool>,
    tool_result_images: bool,
    reasoning_field: ReasoningField,
    http_client: Option<Client>,
}

impl OpenAIBuilder {
    /// A builder configured from the environment: `OPENAI_API_KEY` for the API key and
    /// `OPENAI_BASE_URL` to replace the default `https://api.openai.com/v1`. Unset or empty
    /// variables are left unconfigured. The model is never read from the environment; set it with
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
        let var = |name| var(name).map(|v| v.filter(|v| !v.is_empty()));
        Ok(Self {
            api_key: var("OPENAI_API_KEY")?,
            base_url: var("OPENAI_BASE_URL")?,
            ..Self::default()
        })
    }

    /// The key sent as a bearer token.
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// The API root; `/chat/completions` is appended. Defaults to `https://api.openai.com/v1`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// The model every request is sent to. Required.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The `max_completion_tokens` every request sends: the most tokens a reply may hold. Without
    /// it, requests send none and the server's limit applies.
    pub fn max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Whether requests send `stream_options.include_usage`, which asks the server for the call's
    /// usage. Defaults to true. When false, `stream_options` is left out, for servers that reject
    /// it, and calls report no usage.
    pub fn include_usage(mut self, include: bool) -> Self {
        self.include_usage = Some(include);
        self
    }

    /// Whether images in tool results are sent, for compatible servers that take them. Defaults to
    /// false: the API takes only text there, so such a request fails as unsupported. To send it
    /// all the same, replace the images with `harness_middleware::LowerBlocks`, as with text that
    /// describes them.
    pub fn tool_result_images(mut self, send: bool) -> Self {
        self.tool_result_images = send;
        self
    }

    /// The field reasoning is sent back in. Defaults to
    /// [`ReasoningContent`](ReasoningField::ReasoningContent). A server that does not know the
    /// field may ignore it, and the model then goes on without the reasoning: Ollama reads only
    /// [`Reasoning`](ReasoningField::Reasoning).
    pub fn reasoning_field(mut self, field: ReasoningField) -> Self {
        self.reasoning_field = field;
        self
    }

    /// Send requests with `client` instead of the default one, which follows no redirects and sets
    /// no connect, read or total timeout, so a stalled connection or stream waits indefinitely.
    ///
    /// How `client` behaves is the caller's to configure. Unless it is built with
    /// [`Policy::none`](reqwest::redirect::Policy::none), it follows redirects, which can send
    /// the prompt to another host.
    pub fn http_client(mut self, client: Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// The configured provider. Fails without an API key or a model, or if the default
    /// HTTP client cannot be built.
    pub fn build(self) -> Result<OpenAI, BuildError> {
        let api_key = self.api_key.ok_or(BuildError::MissingCredential)?;
        let model = self.model.ok_or(BuildError::MissingModel)?;
        let client = match self.http_client {
            Some(client) => client,
            None => harness_provider_http::client().map_err(BuildError::HttpClient)?,
        };
        Ok(OpenAI {
            client,
            base_url: self.base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            api_key,
            model,
            max_tokens: self.max_tokens,
            include_usage: self.include_usage.unwrap_or(true),
            tool_result_images: self.tool_result_images,
            reasoning_field: self.reasoning_field,
        })
    }
}

fn tool_result_to_wire(b: &Block, images: bool) -> Result<wire::Message, ProviderError> {
    let tr = b.as_tool_result().ok_or_else(|| unsupported(b, "tool"))?;
    if !images && tr.content.iter().any(|b| matches!(b, Block::Image(_))) {
        return Err(ProviderError::unsupported(
            "OpenAI Chat Completions cannot represent an `image` block in a tool result; rewrite \
             it with `harness_middleware::LowerBlocks`, or set \
             `OpenAIBuilder::tool_result_images` for a server that takes them",
        ));
    }
    if let Some(document) = tr.content.iter().find(|b| matches!(b, Block::Document(_))) {
        return Err(unsupported(document, "tool result"));
    }
    let mut parts =
        tr.content.iter().map(|b| content_part(b, "tool result")).collect::<Result<Vec<_>, _>>()?;
    let texts: Option<Vec<&str>> = parts
        .iter()
        .map(|p| match p {
            ContentPart::Text { text } => Some(text.as_str()),
            ContentPart::ImageUrl { .. } | ContentPart::File { .. } => None,
        })
        .collect();
    // Chat Completions has no error flag on tool messages.
    let content = match texts {
        Some(texts) => {
            let prefix = if tr.is_error { ERROR_PREFIX } else { "" };
            ToolContent::Text(format!("{prefix}{}", texts.join("\n")))
        }
        None => {
            if tr.is_error {
                parts.insert(0, ContentPart::Text { text: ERROR_PREFIX.to_string() });
            }
            ToolContent::Parts(parts)
        }
    };
    Ok(wire::Message::Tool { tool_call_id: tr.id.clone(), content })
}

const ERROR_PREFIX: &str = "Error: ";

fn content_parts(m: &Message, place: &str) -> Result<Vec<ContentPart>, ProviderError> {
    m.content.iter().map(|b| content_part(b, place)).collect()
}

fn text_parts(m: &Message, place: &str) -> Result<Vec<ContentPart>, ProviderError> {
    m.content
        .iter()
        .map(|b| match b.as_text() {
            Some(t) => Ok(ContentPart::Text { text: t.text.clone() }),
            None => Err(unsupported(b, place)),
        })
        .collect()
}

/// Text, JSON (as its text), images and PDFs: the blocks a content part can hold.
fn content_part(b: &Block, place: &str) -> Result<ContentPart, ProviderError> {
    match b {
        Block::Text(t) => Ok(ContentPart::Text { text: t.text.clone() }),
        Block::Json(json) => Ok(ContentPart::Text { text: json.value.to_string() }),
        Block::Image(image) => {
            let url = match &image.source {
                Source::Inline { media_type, data } => format!("data:{media_type};base64,{data}"),
                Source::Url { url, .. } => url.clone(),
                source => return Err(unsupported_source(NAME, b, source)),
            };
            Ok(ContentPart::ImageUrl { image_url: ImageUrlRef { url } })
        }
        Block::Document(document) => {
            let file = match &document.source {
                Source::Inline { media_type, data } if media_type == "application/pdf" => {
                    FileRef::Data {
                        filename: document.title.clone().unwrap_or_else(|| "document.pdf".into()),
                        file_data: format!("data:{media_type};base64,{data}"),
                    }
                }
                Source::File { api, file_id } if api == OpenAI::FILES => {
                    FileRef::Id { file_id: file_id.clone() }
                }
                source => return Err(unsupported_source(NAME, b, source)),
            };
            Ok(ContentPart::File { file })
        }
        Block::ToolUse(_)
        | Block::ToolResult(_)
        | Block::Thinking(_)
        | Block::RedactedThinking(_)
        | Block::Custom(_) => Err(unsupported(b, place)),
    }
}

fn unsupported(b: &Block, place: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "OpenAI Chat Completions cannot represent a `{}` block in a {place} message",
        b.tag()
    ))
}

/// `None` for [`ToolChoice::Auto`], the API's default.
fn wire_tool_choice(c: &ToolChoice) -> Option<WireToolChoice> {
    Some(match c {
        ToolChoice::Auto => return None,
        ToolChoice::Required => WireToolChoice::Mode(Mode::Required),
        ToolChoice::None => WireToolChoice::Mode(Mode::None),
        ToolChoice::Named(name) => WireToolChoice::Named(Named {
            kind: NamedKind::Function,
            function: NamedFunction { name: name.clone() },
        }),
    })
}

impl Provider for OpenAI {
    fn model(&self) -> &str {
        &self.model
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let wire = match self.build_wire(&request) {
            Ok(w) => w,
            Err(e) => return futures::stream::once(async { ProviderEvent::Error(e) }).boxed(),
        };
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let request = self.client.post(&url).bearer_auth(&self.api_key).json(&wire);
        stream_reply(request, Reply::default(), classify)
    }
}

/// Refines an error classified by status with what its `body` says: an exhausted balance or spend
/// limit is a 429 that cannot be waited out, an overloaded model a 503, and a prompt that is too
/// long or an image that cannot be read a 400.
fn classify(error: ProviderError, body: &str) -> ProviderError {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    let error = with_code(error, &body["error"]);
    match error_kind(&body["error"]) {
        Some(
            kind @ (ProviderErrorKind::Other
            | ProviderErrorKind::Overloaded
            | ProviderErrorKind::ContextOverflow
            | ProviderErrorKind::UnreadableMedia),
        ) => error.with_kind(kind),
        _ => error,
    }
}

#[cfg(test)]
mod properties;
#[cfg(test)]
mod tests;
