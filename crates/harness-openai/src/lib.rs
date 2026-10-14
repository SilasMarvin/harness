//! OpenAI Chat Completions provider, and any Chat Completions-compatible API.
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
//! let provider = Arc::new(OpenAIBuilder::from_env()?.default_model("your-model-id").build()?);
//! # Ok(())
//! # }
//! ```

mod streaming;
mod wire;

use futures::stream::BoxStream;
use futures::stream::StreamExt;
use harness_core::Block;
use harness_core::Image;
use harness_core::Json;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderEvent;
use harness_core::Request;
use harness_core::Role;
use harness_core::Text;
use harness_core::Thinking;
use harness_core::ToolChoice;
use harness_core::ToolResult;
use harness_core::ToolUse;
use harness_core::block_type;
use reqwest::Client;
use serde_json::Map;
use serde_json::Value;

use crate::streaming::assemble;
use crate::wire::AssistantContent;
use crate::wire::ContentPart;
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

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// A [`Provider`] for the OpenAI Chat Completions API. Build one with [`OpenAI::builder`] or
/// [`OpenAIBuilder::from_env`].
///
/// Tool results with `is_error` set are sent prefixed `"Error: "`, since the API has no error
/// flag. Reasoning streamed as `reasoning_content`, which compatible servers send, becomes a
/// [`Thinking`] block and is sent back the same way; signed or redacted thinking is unsupported.
/// For a server that rejects `reasoning_content` in its input, drop `Thinking` blocks from
/// requests with `harness_middleware::LowerBlocks`.
/// Every [`ModelParams`] field is sent (`max_tokens` as
/// `max_completion_tokens`, `disable_thinking` as `"reasoning_effort": "none"`), each `extra` entry
/// as a top-level request field. An `extra` key naming a field the provider already sets fails the
/// call as unsupported.
#[derive(Clone)]
pub struct OpenAI {
    client: Client,
    base_url: String,
    api_key: String,
    default_model: String,
    default_max_tokens: Option<u64>,
    include_usage: bool,
}

impl std::fmt::Debug for OpenAI {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAI")
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("default_max_tokens", &self.default_max_tokens)
            .field("include_usage", &self.include_usage)
            .finish_non_exhaustive()
    }
}

impl OpenAI {
    /// A builder with nothing set.
    pub fn builder() -> OpenAIBuilder {
        OpenAIBuilder::default()
    }

    pub(crate) fn build_wire(&self, req: &Request) -> Result<wire::Request, ProviderError> {
        let mut messages: Vec<wire::Message> = Vec::with_capacity(req.messages.len());
        for m in &req.messages {
            messages.extend(message_to_wire(m)?);
        }
        let tools: Vec<wire::Tool> = req
            .tools
            .iter()
            .map(|t| wire::Tool {
                kind: ToolKind::Function,
                function: ToolFunction {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters: t.schema.clone(),
                },
            })
            .collect();
        let model = req.params.model.clone().unwrap_or_else(|| self.default_model.clone());
        let tool_choice = wire_tool_choice(&req.params.tool_choice);
        Ok(wire::Request {
            model,
            messages,
            tools,
            stream: true,
            stream_options: self.include_usage.then_some(StreamOptions { include_usage: true }),
            temperature: req.params.temperature,
            max_completion_tokens: req.params.max_tokens.or(self.default_max_tokens),
            tool_choice,
            stop: req.params.stop.clone(),
            extra: extra_fields(&req.params)?,
        })
    }
}

fn extra_fields(params: &ModelParams) -> Result<Map<String, Value>, ProviderError> {
    let mut extra = params.extra.clone();
    if let Some(key) = extra.keys().find(|k| wire::Request::FIELDS.contains(&k.as_str())) {
        return Err(ProviderError::unsupported(format!(
            "ModelParams::extra key `{key}` names a field the OpenAI provider sets itself"
        )));
    }
    if params.disable_thinking && extra.insert("reasoning_effort".into(), "none".into()).is_some() {
        return Err(ProviderError::unsupported(
            "ModelParams::disable_thinking and the ModelParams::extra key `reasoning_effort` both \
             set `reasoning_effort`",
        ));
    }
    Ok(extra)
}

/// Why an [`OpenAIBuilder`] could not build a provider.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// No API key was set.
    #[error("no API key: call `api_key` or set OPENAI_API_KEY")]
    MissingCredential,
    /// No default model was set.
    #[error("no model: call `default_model`")]
    MissingModel,
    /// An environment variable read by `from_env` is not valid unicode.
    #[error("environment variable {0} is not valid unicode")]
    InvalidEnv(&'static str),
    /// The default HTTP client could not be built.
    #[error("building the HTTP client failed: {0}")]
    HttpClient(#[source] reqwest::Error),
}

/// Configures an [`OpenAI`] provider. An API key and a default model are required.
#[derive(Default)]
pub struct OpenAIBuilder {
    api_key: Option<String>,
    base_url: Option<String>,
    default_model: Option<String>,
    default_max_tokens: Option<u64>,
    include_usage: Option<bool>,
    http_client: Option<Client>,
}

impl OpenAIBuilder {
    /// A builder configured from the environment: `OPENAI_API_KEY` for the API key and
    /// `OPENAI_BASE_URL` to replace the default `https://api.openai.com/v1`. Unset or empty
    /// variables are left unconfigured. The model is never read from the environment; set it with
    /// [`default_model`](Self::default_model).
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

    /// The model for requests whose `ModelParams::model` is unset. Required.
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(model.into());
        self
    }

    /// `max_completion_tokens` for requests whose `ModelParams::max_tokens` is unset. Without it,
    /// such requests send none and the server's limit applies.
    pub fn default_max_tokens(mut self, max_tokens: u64) -> Self {
        self.default_max_tokens = Some(max_tokens);
        self
    }

    /// Whether requests send `stream_options.include_usage`, which asks the server for the call's
    /// usage. Defaults to true. When false, `stream_options` is left out, for servers that reject
    /// it, and calls report no usage.
    pub fn include_usage(mut self, include: bool) -> Self {
        self.include_usage = Some(include);
        self
    }

    /// Send requests with `client` instead of a default one.
    pub fn http_client(mut self, client: Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// The configured provider. Fails without an API key or a default model, or if the default
    /// HTTP client cannot be built.
    pub fn build(self) -> Result<OpenAI, BuildError> {
        let api_key = self.api_key.ok_or(BuildError::MissingCredential)?;
        let default_model = self.default_model.ok_or(BuildError::MissingModel)?;
        let client = match self.http_client {
            Some(client) => client,
            None => Client::builder().build().map_err(BuildError::HttpClient)?,
        };
        Ok(OpenAI {
            client,
            base_url: self.base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            api_key,
            default_model,
            default_max_tokens: self.default_max_tokens,
            include_usage: self.include_usage.unwrap_or(true),
        })
    }
}

/// Convert one harness `Message` into OpenAI messages.
///
/// A tool message flattens to one OpenAI tool message per `ToolResult` block (OpenAI requires one
/// tool message per `tool_call_id`). Every other role maps to a single OpenAI message.
fn message_to_wire(m: &Message) -> Result<Vec<wire::Message>, ProviderError> {
    match m.role {
        Role::Tool => m.content.iter().map(|b| tool_result_to_wire(b.as_ref())).collect(),
        Role::System => Ok(vec![wire::Message::System { content: text_parts(m, "system")? }]),
        Role::User => Ok(vec![wire::Message::User { content: content_parts(m, "user")? }]),
        Role::Assistant => {
            let mut parts: Vec<ContentPart> = Vec::new();
            let mut reasoning_content: Option<String> = None;
            let mut tool_calls: Vec<ToolCall> = Vec::new();
            for b in &m.content {
                if let Some(part) = content_part(b.as_ref()) {
                    parts.push(part);
                } else if let Some(th) = b.as_any().downcast_ref::<Thinking>() {
                    // The wire has nowhere to carry a signature.
                    if th.signature.is_some() {
                        return Err(ProviderError::unsupported(
                            "OpenAI Chat Completions cannot represent a signed `thinking` block",
                        ));
                    }
                    reasoning_content.get_or_insert_default().push_str(&th.text);
                } else if let Some(tu) = b.as_any().downcast_ref::<ToolUse>() {
                    tool_calls.push(ToolCall {
                        id: tu.id.clone(),
                        kind: ToolCallKind::Function,
                        function: ToolCallFunction {
                            name: tu.name.clone(),
                            arguments: tool_arguments(&tu.input),
                        },
                    });
                } else {
                    return Err(unsupported(b.as_ref(), "assistant"));
                }
            }
            let content = if parts.is_empty() {
                AssistantContent::Null
            } else {
                AssistantContent::Parts(parts)
            };
            Ok(vec![wire::Message::Assistant { content, reasoning_content, tool_calls }])
        }
    }
}

/// A string input holds raw arguments that were not a JSON object, sent back verbatim.
fn tool_arguments(input: &Value) -> String {
    match input {
        Value::String(raw) => raw.clone(),
        other => other.to_string(),
    }
}

fn tool_result_to_wire(b: &dyn Block) -> Result<wire::Message, ProviderError> {
    let tr = b.as_any().downcast_ref::<ToolResult>().ok_or_else(|| unsupported(b, "tool"))?;
    let mut parts = Vec::with_capacity(tr.content.len());
    for b in &tr.content {
        parts.push(content_part(b.as_ref()).ok_or_else(|| unsupported(b.as_ref(), "tool result"))?);
    }
    // Chat Completions has no error flag on tool messages.
    if tr.is_error {
        parts.insert(0, ContentPart::Text { text: ERROR_PREFIX.to_string() });
    }
    let text_only = parts.iter().all(|p| matches!(p, ContentPart::Text { .. }));
    let content = if text_only {
        ToolContent::Text(
            parts
                .into_iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect(),
        )
    } else {
        ToolContent::Parts(parts)
    };
    Ok(wire::Message::Tool { tool_call_id: tr.id.clone(), content })
}

const ERROR_PREFIX: &str = "Error: ";

fn content_parts(m: &Message, place: &str) -> Result<Vec<ContentPart>, ProviderError> {
    m.content
        .iter()
        .map(|b| content_part(b.as_ref()).ok_or_else(|| unsupported(b.as_ref(), place)))
        .collect()
}

fn text_parts(m: &Message, place: &str) -> Result<Vec<ContentPart>, ProviderError> {
    m.content
        .iter()
        .map(|b| match b.as_any().downcast_ref::<Text>() {
            Some(t) => Ok(ContentPart::Text { text: t.text.clone() }),
            None => Err(unsupported(b.as_ref(), place)),
        })
        .collect()
}

fn content_part(b: &dyn Block) -> Option<ContentPart> {
    let any = b.as_any();
    if let Some(t) = any.downcast_ref::<Text>() {
        Some(ContentPart::Text { text: t.text.clone() })
    } else if let Some(json) = any.downcast_ref::<Json>() {
        Some(ContentPart::Text { text: json.value.to_string() })
    } else {
        any.downcast_ref::<Image>().map(|img| ContentPart::ImageUrl {
            image_url: ImageUrlRef { url: format!("data:{};base64,{}", img.media_type, img.data) },
        })
    }
}

fn unsupported(b: &dyn Block, place: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "OpenAI Chat Completions cannot represent a `{}` block in a {place} message",
        block_type(b)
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
    fn default_model(&self) -> &str {
        &self.default_model
    }

    fn complete(&self, request: Request) -> BoxStream<'static, ProviderEvent> {
        let wire = match self.build_wire(&request) {
            Ok(w) => w,
            Err(e) => return futures::stream::once(async { ProviderEvent::Error(e) }).boxed(),
        };
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let send_fut = self.client.post(&url).bearer_auth(&self.api_key).json(&wire).send();
        Box::pin(async_stream::stream! {
            let response = match send_fut.await {
                Ok(r) => r,
                Err(e) => {
                    yield ProviderEvent::Error(ProviderError::transport(format!("{url}: {e}")));
                    return;
                }
            };
            if !response.status().is_success() {
                let status = response.status().as_u16();
                let body = response
                    .text()
                    .await
                    .unwrap_or_else(|e| format!("<failed to read body: {e}>"));
                yield ProviderEvent::Error(ProviderError::http(status, &body));
                return;
            }
            let parser = eventsource_stream::EventStream::new(response.bytes_stream());
            let mut events = Box::pin(assemble(parser.map(|r| r.map_err(sse_error))));
            while let Some(ev) = events.next().await {
                yield ev;
            }
        })
    }
}

/// A failure of the byte stream under the SSE parser is `Transport`; malformed SSE is `Stream`.
fn sse_error<E: std::fmt::Display>(e: eventsource_stream::EventStreamError<E>) -> ProviderError {
    match e {
        eventsource_stream::EventStreamError::Transport(e) => {
            ProviderError::transport(format!("sse transport: {e}"))
        }
        e => ProviderError::stream(format!("sse: {e}")),
    }
}

#[cfg(test)]
mod tests;
