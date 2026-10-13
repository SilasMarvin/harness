use std::sync::Arc;

use futures::stream::BoxStream;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::content::Message;

/// Why the model stopped generating. Serializes as the string [`as_str`](Self::as_str) returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", from = "String")]
pub enum StopReason {
    /// The model finished its reply.
    EndTurn,
    /// The model stopped to have its tool uses answered.
    ToolUse,
    /// The reply hit the output token limit.
    MaxTokens,
    /// The reply hit one of [`ModelParams::stop`].
    StopSequence,
    /// The model declined to answer.
    Refusal,
    /// The provider paused a long-running turn; calling the model again with the paused message
    /// in history resumes it.
    Pause,
    /// A stop reason this crate has no variant for, verbatim from the provider.
    Other(String),
}

impl StopReason {
    /// The provider-neutral name, such as `end_turn`; the provider's own string for `Other`.
    pub fn as_str(&self) -> &str {
        match self {
            StopReason::EndTurn => "end_turn",
            StopReason::ToolUse => "tool_use",
            StopReason::MaxTokens => "max_tokens",
            StopReason::StopSequence => "stop_sequence",
            StopReason::Refusal => "refusal",
            StopReason::Pause => "pause",
            StopReason::Other(s) => s,
        }
    }
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<StopReason> for String {
    fn from(stop: StopReason) -> Self {
        match stop {
            StopReason::Other(s) => s,
            known => known.as_str().to_string(),
        }
    }
}

impl From<String> for StopReason {
    fn from(s: String) -> Self {
        match s.as_str() {
            "end_turn" => StopReason::EndTurn,
            "tool_use" => StopReason::ToolUse,
            "max_tokens" => StopReason::MaxTokens,
            "stop_sequence" => StopReason::StopSequence,
            "refusal" => StopReason::Refusal,
            "pause" => StopReason::Pause,
            _ => StopReason::Other(s),
        }
    }
}

/// Live streaming deltas. They drive [`TextDelta`](crate::TextDelta) and
/// [`ThinkingDelta`](crate::ThinkingDelta) events and are never stored in history; the final
/// content arrives in `ProviderEvent::Done`.
#[derive(Debug)]
pub enum Delta {
    /// A piece of reply text.
    Text(String),
    /// A piece of reasoning text.
    Thinking(String),
}

/// One item of a [`Provider::complete`] stream. A successful stream ends with `Done`.
#[derive(Debug)]
pub enum ProviderEvent {
    /// Streaming progress.
    Delta(Delta),
    /// Progress that carries no content, so a consumer can tell a slow reply from a stalled one.
    /// Core ignores it.
    Progress(ProviderProgress),
    /// The complete reply.
    Done {
        /// The reply's blocks.
        content: crate::content::Content,
        /// Why the model stopped.
        stop: StopReason,
        /// Tokens the call used.
        usage: Usage,
    },
    /// The call failed.
    Error(ProviderError),
}

/// What a [`ProviderEvent::Progress`] reports. Keepalives and empty fragments are not progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderProgress {
    /// A non-empty piece of a tool call's arguments arrived.
    ToolArguments,
}

/// What went wrong in a [`ProviderError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    /// Too many requests.
    RateLimited,
    /// The provider is temporarily over capacity.
    Overloaded,
    /// Credentials were missing or rejected.
    Auth,
    /// The provider rejected the request as malformed.
    InvalidRequest,
    /// The provider failed internally.
    Server,
    /// The connection failed.
    Transport,
    /// The response stream was malformed or reported an error mid-stream.
    Stream,
    /// The request or response holds something the provider cannot represent.
    Unsupported,
    /// Anything else.
    Other,
}

impl ProviderErrorKind {
    /// Kinds that a later identical request may succeed at.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::RateLimited | Self::Overloaded | Self::Server | Self::Transport)
    }
}

/// A failed model call.
#[derive(Clone, Debug)]
pub struct ProviderError {
    /// What went wrong.
    pub kind: ProviderErrorKind,
    /// HTTP status of the failed response, when there was one.
    pub status: Option<u16>,
    /// Human-readable detail.
    pub message: String,
}

impl ProviderError {
    /// Response bodies embedded in messages are cut to this many bytes.
    pub const MAX_BODY_LEN: usize = 2000;

    /// An error of `kind`.
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self { kind, status: None, message: message.into() }
    }

    /// Whether an identical request may succeed later: the kind
    /// [is transient](ProviderErrorKind::is_transient).
    pub fn retryable(&self) -> bool {
        self.kind.is_transient()
    }

    /// An [`Unsupported`](ProviderErrorKind::Unsupported) error.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Unsupported, message)
    }

    /// A [`Stream`](ProviderErrorKind::Stream) error.
    pub fn stream(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Stream, message)
    }

    /// A [`Transport`](ProviderErrorKind::Transport) error.
    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Transport, message)
    }

    /// A non-success HTTP response, classified by status. `body` is truncated to
    /// [`MAX_BODY_LEN`](Self::MAX_BODY_LEN).
    pub fn http(status: u16, body: &str) -> Self {
        let kind = match status {
            429 => ProviderErrorKind::RateLimited,
            529 => ProviderErrorKind::Overloaded,
            401 | 403 => ProviderErrorKind::Auth,
            400 | 404 | 413 | 422 => ProviderErrorKind::InvalidRequest,
            500..=599 => ProviderErrorKind::Server,
            _ => ProviderErrorKind::Other,
        };
        let message = format!("http {status}: {}", truncate(body.trim(), Self::MAX_BODY_LEN));
        Self { status: Some(status), ..Self::new(kind, message) }
    }

    /// The same error reclassified as `kind`.
    pub fn with_kind(self, kind: ProviderErrorKind) -> Self {
        Self { kind, ..self }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.kind)?;
        if self.retryable() {
            f.write_str(" (retryable)")?;
        }
        write!(f, ": {}", self.message)
    }
}

impl std::error::Error for ProviderError {}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Token counts for one model call. `input_tokens` excludes tokens read from or written to the
/// provider's prompt cache; those are counted separately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Uncached input tokens.
    pub input_tokens: u64,
    /// Generated tokens.
    pub output_tokens: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read_input_tokens: u64,
    /// Input tokens written to the prompt cache.
    pub cache_creation_input_tokens: u64,
}

impl Usage {
    /// Every input token, cached or not.
    pub fn total_input(&self) -> u64 {
        self.input_tokens + self.cache_read_input_tokens + self.cache_creation_input_tokens
    }
}

/// Whether and which tools the model must call.
#[derive(Clone, Debug)]
pub enum ToolChoice {
    /// The model decides.
    Auto,
    /// The model must call at least one tool.
    Required,
    /// The model must not call tools.
    None,
    /// The model must call the named tool.
    Named(String),
}

/// Per-agent model settings. `None` and empty fields leave the provider's default.
#[derive(Clone, Debug)]
pub struct ModelParams {
    /// Model name. Like `extra`, it belongs to the agent: a middleware that sends the request to
    /// a different provider should set the model that provider expects.
    pub model: Option<String>,
    /// Sampling temperature.
    pub temperature: Option<f32>,
    /// Output token limit.
    pub max_tokens: Option<u32>,
    /// Stop sequences.
    pub stop: Vec<String>,
    /// Tool choice.
    pub tool_choice: Option<ToolChoice>,
    /// Provider-specific request fields, merged into the request body. They belong to the agent,
    /// not to a provider: a middleware that sends the request to a different provider (a
    /// fallback, say) sends these fields too, so it should rewrite them for that provider.
    pub extra: Map<String, Value>,
}

impl Default for ModelParams {
    fn default() -> Self {
        Self {
            model: None,
            temperature: None,
            max_tokens: None,
            stop: Vec::new(),
            tool_choice: None,
            extra: Map::new(),
        }
    }
}

/// A tool as described to the model.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    /// The tool's name.
    pub name: String,
    /// What the tool does and when to use it.
    pub description: String,
    /// JSON Schema for the tool's input. In a [`ToolSet`](crate::ToolSet)'s specs it is the
    /// tool's [`DynTool::schema`](crate::DynTool::schema), given `"type": "object"` if its root
    /// had no `type`.
    pub schema: Value,
}

/// Everything a provider needs for one model call.
#[derive(Clone, Debug)]
pub struct Request {
    /// The conversation so far.
    pub messages: Vec<Arc<Message>>,
    /// Tools the model may call. Model APIs take only an object as a tool's input, so a spec
    /// added here, outside a [`ToolSet`](crate::ToolSet), needs a schema whose root is
    /// `"type": "object"`.
    pub tools: Vec<ToolSpec>,
    /// Model settings.
    pub params: ModelParams,
}

impl Request {
    /// Force the model to call at least one tool on this turn.
    /// Maps to the provider's `tool_choice: any` (Anthropic) /
    /// `tool_choice: required` (OpenAI) at the wire layer.
    pub fn force_tool_call(mut self) -> Self {
        self.params.tool_choice = Some(ToolChoice::Required);
        self
    }
}

/// A model backend.
pub trait Provider: Send + Sync {
    /// Stream the model's reply to `request`. The stream ends with [`ProviderEvent::Done`] or
    /// yields a [`ProviderEvent::Error`].
    fn complete(&self, request: Request) -> BoxStream<'static, ProviderEvent>;
}
