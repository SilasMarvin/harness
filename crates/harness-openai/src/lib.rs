//! OpenAI Chat Completions provider, and any Chat Completions-compatible API.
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

mod request;
mod streaming;
mod wire;

use futures::stream::BoxStream;
use futures::stream::StreamExt;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Request;
use reqwest::Client;

use crate::request::extra_fields;
use crate::request::message_to_wire;
use crate::request::wire_tool_choice;
use crate::streaming::assemble;
use crate::wire::StreamOptions;
use crate::wire::ToolFunction;
use crate::wire::ToolKind;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const MAX_ERROR_BODY_LEN: usize = 2000;

/// A [`Provider`] for the OpenAI Chat Completions API. Build one with [`OpenAI::builder`] or
/// [`OpenAIBuilder::from_env`].
///
/// Tool results with `is_error` set are sent prefixed `"Error: "`, since the API has no error
/// flag. Reasoning streamed as `reasoning_content`, which compatible servers send, becomes a
/// [`Thinking`](harness_core::Thinking) block and is sent back the same way; signed or redacted
/// thinking is unsupported.
/// For a server that rejects `reasoning_content` in its input, drop `Thinking` blocks from
/// requests with `harness_middleware::LowerBlocks`.
/// Every [`ModelParams`](harness_core::ModelParams) field is sent (`max_tokens` as
/// `max_completion_tokens`), each `extra` entry as a top-level request field. An `extra` key naming
/// a field the provider already sets fails the call as unsupported.
#[derive(Clone)]
pub struct OpenAI {
    client: Client,
    base_url: String,
    api_key: String,
    default_model: String,
}

impl std::fmt::Debug for OpenAI {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAI")
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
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
        let tool_choice = req.params.tool_choice.as_ref().map(wire_tool_choice);
        Ok(wire::Request {
            model,
            messages,
            tools,
            stream: true,
            stream_options: StreamOptions { include_usage: true },
            temperature: req.params.temperature,
            max_completion_tokens: req.params.max_tokens,
            tool_choice,
            stop: req.params.stop.clone(),
            extra: extra_fields(&req.params.extra)?,
        })
    }
}

/// Why an [`OpenAIBuilder`] could not build a provider.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// No API key was set.
    #[error("no API key: call `api_key` or set OPENAI_API_KEY")]
    MissingApiKey,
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

    /// Send requests with `client` instead of a default one.
    pub fn http_client(mut self, client: Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// The configured provider. Fails without an API key or a default model, or if the default
    /// HTTP client cannot be built.
    pub fn build(self) -> Result<OpenAI, BuildError> {
        let api_key = self.api_key.ok_or(BuildError::MissingApiKey)?;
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
        })
    }
}

impl Provider for OpenAI {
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
                yield ProviderEvent::Error(http_error(status, &body));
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

fn http_error(status: u16, body: &str) -> ProviderError {
    let kind = match status {
        429 => ProviderErrorKind::RateLimited,
        529 => ProviderErrorKind::Overloaded,
        401 | 403 => ProviderErrorKind::Auth,
        400 | 404 | 413 | 422 => ProviderErrorKind::InvalidRequest,
        500..=599 => ProviderErrorKind::Server,
        _ => ProviderErrorKind::Other,
    };
    let message = format!("http {status}: {}", truncate_error_body(body.trim()));
    ProviderError { status: Some(status), ..ProviderError::new(kind, message) }
}

fn truncate_error_body(body: &str) -> String {
    if body.len() <= MAX_ERROR_BODY_LEN {
        return body.to_string();
    }
    let mut end = MAX_ERROR_BODY_LEN;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &body[..end])
}

#[cfg(test)]
mod tests;
