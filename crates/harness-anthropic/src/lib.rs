//! A harness-core provider for the Anthropic Messages API and Anthropic-compatible APIs.
//!
//! The provider sends each request once and never retries: a failure, retryable or not, is
//! returned as is. Layer `harness_middleware::Retry` to retry.
//!
//! ```no_run
//! # fn main() -> Result<(), harness_anthropic::BuildError> {
//! use std::sync::Arc;
//!
//! use harness_anthropic::AnthropicBuilder;
//!
//! // Reads ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN, and ANTHROPIC_BASE_URL.
//! let provider =
//!     Arc::new(AnthropicBuilder::from_env()?.model("your-model-id").max_tokens(4096).build()?);
//! # Ok(())
//! # }
//! ```

mod streaming;
mod wire;

use std::sync::Arc;

use futures::stream::BoxStream;
use futures::stream::StreamExt;
use harness_core::Block;
use harness_core::Message;
use harness_core::ModelParams;
use harness_core::ModelRequest;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderErrorKind;
use harness_core::ProviderEvent;
use harness_core::Role;
use harness_core::ToolChoice;
use harness_provider_http::stream_reply;
use harness_provider_http::tool_input_object;
use reqwest::Client;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::streaming::Reply;
use crate::streaming::is_spend_limit;
use crate::wire::ContentBlock;
use crate::wire::ImageSource;
use crate::wire::ToolChoice as WireToolChoice;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// A [`Provider`] for the Anthropic Messages API. Build one with [`Anthropic::builder`] or
/// [`AnthropicBuilder::from_env`].
///
/// Every [`ModelParams`] field is sent:
/// `disable_thinking` as `"thinking": {"type": "disabled"}`, and each `extra` entry as a top-level
/// request field. An `extra` key naming a field the provider already sets fails the call as
/// unsupported.
///
/// [`Thinking`](Block::Thinking) blocks are sent as given. The Anthropic API rejects one without a
/// signature with a 400, so for history from another provider, drop or convert unsigned `Thinking`
/// blocks in requests with `harness_middleware::LowerBlocks`.
///
/// With manual extended thinking (an `extra` entry `"thinking": {"type": "enabled", ...}`), the API
/// requires the assistant turn in progress to begin with a thinking block. A request in that mode
/// whose turn does not, such as a tool loop begun on another provider or with thinking off, is
/// sent without `thinking`. The turn in progress is the messages after the last run of
/// consecutive user messages that holds no tool result. Adaptive thinking has no such requirement
/// and is sent as given.
///
/// A model output block of a type this provider does not parse, such as `server_tool_use`, is kept
/// as a [`Custom`](Block::Custom) block, and a custom block is sent as the JSON it holds, for the
/// API to accept or reject. One whose tag has a `.` in it, as an application's
/// [`CustomBlock`](harness_core::CustomBlock) should, is none of the API's and is unsupported. A
/// reply with citations fails the call as unsupported.
///
/// System messages are sent in the request's `system` field wherever they are in the history.
/// Text blocks that are empty or only white space are left out, since the API rejects them, and so
/// are messages with nothing else in them. A request that ends in an assistant message, or holds
/// none, because a user message was left out is unsupported: the API would go on with that
/// assistant message as if it were the start of its reply.
///
/// A failed tool result with no text says `The tool failed without a message.`, since the API
/// rejects one with no content. One that holds an image is unsupported, since the API takes only
/// text in it: drop or replace the image with `harness_middleware::LowerBlocks`.
///
/// A reply has [`ToolUse`](Block::ToolUse) blocks only if the model finished it: one that stopped
/// for any reason but `EndTurn`, `ToolUse` or `Pause`, such as the output token limit, has none,
/// since its last call may lack arguments. Finished tool input that is not a JSON object, or holds
/// an integer that 64 bits do not, is kept as a string of the text the model wrote, and sent back
/// as `{"raw_arguments": "<text>"}`. A response that ends before the API's `message_stop` event
/// fails the call with a retryable error.
#[derive(Clone, Debug)]
pub struct Anthropic {
    client: Client,
    base_url: String,
    credential: Credential,
    model: String,
    max_tokens: u64,
}

#[derive(Clone)]
enum Credential {
    /// Sent as `x-api-key`.
    ApiKey(String),
    /// Sent as `Authorization: Bearer`.
    AuthToken(String),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credential::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
            Credential::AuthToken(_) => f.write_str("AuthToken(<redacted>)"),
        }
    }
}

impl Anthropic {
    /// A builder with nothing set.
    pub fn builder() -> AnthropicBuilder {
        AnthropicBuilder::default()
    }

    pub(crate) fn build_wire(&self, req: &ModelRequest) -> Result<wire::Request, ProviderError> {
        check_temperature(&req.params)?;
        let (system, messages) = split_messages(&req.messages)?;
        let tools = req
            .tools
            .iter()
            .map(|t| wire::Tool {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.input_schema.clone(),
            })
            .collect();
        let tool_choice = wire_tool_choice(&req.params.tool_choice);

        Ok(wire::Request {
            model: self.model.clone(),
            max_tokens: self.max_tokens,
            system,
            tools,
            temperature: req.params.temperature,
            stream: true,
            tool_choice,
            stop_sequences: req.params.stop_sequences.clone(),
            extra: extra_fields(&req.params, &messages)?,
            messages,
        })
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

fn extra_fields(
    params: &ModelParams,
    messages: &[wire::Message],
) -> Result<Map<String, Value>, ProviderError> {
    let mut extra = params.extra.clone();
    if let Some(key) = extra.keys().find(|k| wire::Request::FIELDS.contains(&k.as_str())) {
        return Err(ProviderError::unsupported(format!(
            "ModelParams::extra key `{key}` names a field the Anthropic provider sets itself"
        )));
    }
    if params.disable_thinking
        && extra.insert("thinking".into(), json!({"type": "disabled"})).is_some()
    {
        return Err(ProviderError::unsupported(
            "ModelParams::disable_thinking and the ModelParams::extra key `thinking` both set \
             `thinking`",
        ));
    }
    let manual_thinking = extra
        .get("thinking")
        .and_then(|thinking| thinking.get("type"))
        .is_some_and(|kind| kind == "enabled");
    if manual_thinking && !turn_in_progress_begins_with_thinking(messages) {
        extra.remove("thinking");
    }
    Ok(extra)
}

/// Whether the first assistant message after the last run of user messages holding no tool result
/// begins with a thinking block; true when there is no such assistant message.
fn turn_in_progress_begins_with_thinking(messages: &[wire::Message]) -> bool {
    let mut turn_start = 0;
    let mut i = 0;
    while i < messages.len() {
        let run = messages[i..].iter().take_while(|m| m.role == messages[i].role).count();
        let holds_tool_result = messages[i..i + run]
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        if messages[i].role == wire::Role::User && !holds_tool_result {
            turn_start = i + run;
        }
        i += run;
    }
    messages[turn_start..].iter().find(|m| m.role == wire::Role::Assistant).is_none_or(|m| {
        matches!(
            m.content.first(),
            Some(ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. })
        )
    })
}

/// Why an [`AnthropicBuilder`] could not build a provider.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// Neither an API key nor an auth token was set.
    #[error(
        "no credential: call `api_key` or `auth_token`, or set ANTHROPIC_API_KEY or \
         ANTHROPIC_AUTH_TOKEN"
    )]
    MissingCredential,
    /// `from_env` found both credential variables set.
    #[error("both ANTHROPIC_API_KEY and ANTHROPIC_AUTH_TOKEN are set; set only one")]
    ConflictingCredentials,
    /// No model was set.
    #[error("no model: call `model`")]
    MissingModel,
    /// No output token limit was set.
    #[error("no output token limit: call `max_tokens`")]
    MissingMaxTokens,
    /// An environment variable read by `from_env` is not valid unicode.
    #[error("environment variable {0} is not valid unicode")]
    InvalidEnv(&'static str),
    /// The default HTTP client could not be built.
    #[error("building the HTTP client failed: {0}")]
    HttpClient(#[source] reqwest::Error),
}

/// Configures an [`Anthropic`] provider. A credential, a model, and an output token limit are
/// required.
#[derive(Default)]
pub struct AnthropicBuilder {
    credential: Option<Credential>,
    base_url: Option<String>,
    model: Option<String>,
    max_tokens: Option<u64>,
    http_client: Option<Client>,
}

impl AnthropicBuilder {
    /// A builder configured from the environment:
    ///
    /// - `ANTHROPIC_API_KEY`: sent as `x-api-key`.
    /// - `ANTHROPIC_AUTH_TOKEN`: sent as a bearer token, for gateways and compatible APIs that
    ///   expect one. Setting both is an error.
    /// - `ANTHROPIC_BASE_URL`: replaces the default `https://api.anthropic.com`.
    ///
    /// Unset or empty variables are left unconfigured. The model is never read from the
    /// environment; set it with [`model`](Self::model).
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
        let credential = match (var("ANTHROPIC_API_KEY")?, var("ANTHROPIC_AUTH_TOKEN")?) {
            (Some(_), Some(_)) => return Err(BuildError::ConflictingCredentials),
            (Some(key), None) => Some(Credential::ApiKey(key)),
            (None, Some(token)) => Some(Credential::AuthToken(token)),
            (None, None) => None,
        };
        Ok(Self { credential, base_url: var("ANTHROPIC_BASE_URL")?, ..Self::default() })
    }

    /// Authenticate with an API key, sent as `x-api-key`. Replaces any earlier credential.
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.credential = Some(Credential::ApiKey(key.into()));
        self
    }

    /// Authenticate with a bearer token, sent as `Authorization: Bearer`. Replaces any earlier
    /// credential.
    pub fn auth_token(mut self, token: impl Into<String>) -> Self {
        self.credential = Some(Credential::AuthToken(token.into()));
        self
    }

    /// The API root; `/v1/messages` is appended. Defaults to `https://api.anthropic.com`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// The model every request is sent to. Required.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The `max_tokens` every request sends: the most tokens a reply may hold. Required.
    pub fn max_tokens(mut self, max_tokens: u64) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Send requests with `client` instead of the default one, which follows no redirects and sets
    /// no connect, read or total timeout, so a stalled connection or stream waits indefinitely.
    ///
    /// How `client` behaves is the caller's to configure. Unless it is built with
    /// [`Policy::none`](reqwest::redirect::Policy::none), it follows redirects, which can send
    /// the prompt and, in `x-api-key`, the API key to another host.
    pub fn http_client(mut self, client: Client) -> Self {
        self.http_client = Some(client);
        self
    }

    /// The configured provider. Fails without a credential, a model, or an output token limit, or
    /// if the default HTTP client cannot be built.
    pub fn build(self) -> Result<Anthropic, BuildError> {
        let credential = self.credential.ok_or(BuildError::MissingCredential)?;
        let model = self.model.ok_or(BuildError::MissingModel)?;
        let max_tokens = self.max_tokens.ok_or(BuildError::MissingMaxTokens)?;
        let client = match self.http_client {
            Some(client) => client,
            None => harness_provider_http::client().map_err(BuildError::HttpClient)?,
        };
        Ok(Anthropic {
            client,
            base_url: self.base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            credential,
            model,
            max_tokens,
        })
    }
}

/// Hoists `Role::System` messages into the top-level `system` string (joined with blank lines) and
/// converts every other message into a wire `Message`. Tool results travel in user messages, since
/// the API has no tool role. Consecutive same-role messages are sent as they are; the API merges
/// them into one turn. Blank text is omitted, since the API rejects it, and so are messages left
/// without blocks.
fn split_messages(
    messages: &[Arc<Message>],
) -> Result<(Option<String>, Vec<wire::Message>), ProviderError> {
    let mut system_chunks: Vec<String> = Vec::new();
    let mut wire_messages: Vec<wire::Message> = Vec::with_capacity(messages.len());
    // Whether a user message was left out after the last one kept.
    let mut user_left_out = false;
    for m in messages {
        let role = match m.role {
            Role::System => {
                for b in &m.content {
                    let Some(t) = b.as_text() else {
                        return Err(unsupported(b, "system message"));
                    };
                    if !is_blank(&t.text) {
                        system_chunks.push(t.text.clone());
                    }
                }
                continue;
            }
            Role::User | Role::Tool => wire::Role::User,
            Role::Assistant => wire::Role::Assistant,
        };
        let place = format!("{} message", role_name(m.role));
        let mut content = Vec::with_capacity(m.content.len());
        for b in &m.content {
            if !belongs(b, m.role) {
                return Err(unsupported(b, &place));
            }
            content.push(block_to_wire(b, &place)?);
        }
        content.retain(|b| !is_blank_text(b));
        if content.is_empty() {
            user_left_out |= role == wire::Role::User;
            continue;
        }
        user_left_out = false;
        wire_messages.push(wire::Message { role, content });
    }
    if user_left_out && wire_messages.last().is_none_or(|m| m.role == wire::Role::Assistant) {
        return Err(ProviderError::unsupported(
            "Anthropic cannot represent a user message with no text but white space at the end of \
             a request",
        ));
    }
    let system = if system_chunks.is_empty() { None } else { Some(system_chunks.join("\n\n")) };
    Ok((system, wire_messages))
}

/// Whether a message from `role` may hold `b`. The API takes tool results from the user, so it
/// would read a tool message's other blocks as the user's words.
fn belongs(b: &Block, role: Role) -> bool {
    match b {
        Block::Text(_) | Block::Json(_) | Block::Image(_) | Block::Custom(_) => role != Role::Tool,
        Block::ToolUse(_) | Block::Thinking(_) | Block::RedactedThinking(_) => {
            role == Role::Assistant
        }
        Block::ToolResult(_) => role == Role::Tool,
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

fn is_blank_text(b: &ContentBlock) -> bool {
    matches!(b, ContentBlock::Text { text } if is_blank(text))
}

/// What a failed tool result with no content of its own says.
const FAILED: &str = "The tool failed without a message.";

fn block_to_wire(b: &Block, place: &str) -> Result<ContentBlock, ProviderError> {
    match b {
        Block::Text(_) | Block::Json(_) | Block::Image(_) => media_to_wire(b, place),
        Block::ToolResult(tr) => {
            let mut content = tr
                .content
                .iter()
                .map(|b| media_to_wire(b, "tool result"))
                .collect::<Result<Vec<_>, _>>()?;
            content.retain(|b| !is_blank_text(b));
            if tr.is_error {
                if content.iter().any(|b| matches!(b, ContentBlock::Image { .. })) {
                    return Err(ProviderError::unsupported(
                        "Anthropic cannot represent an `image` block in a failed tool result; \
                         rewrite it with `harness_middleware::LowerBlocks`",
                    ));
                }
                if content.is_empty() {
                    content.push(ContentBlock::Text { text: FAILED.into() });
                }
            }
            Ok(ContentBlock::ToolResult {
                tool_use_id: tr.id.clone(),
                is_error: tr.is_error,
                content,
            })
        }
        Block::ToolUse(tu) => Ok(ContentBlock::ToolUse {
            id: tu.id.clone(),
            name: tu.name.clone(),
            input: tool_input_object(&tu.input),
        }),
        Block::Thinking(th) => Ok(ContentBlock::Thinking {
            thinking: th.text.clone(),
            signature: th.signature.clone(),
        }),
        Block::RedactedThinking(rt) => Ok(ContentBlock::RedactedThinking { data: rt.data.clone() }),
        Block::Custom(custom) if custom.tag().contains('.') => Err(unsupported(b, place)),
        Block::Custom(custom) => {
            let mut data = Map::with_capacity(custom.data().len() + 1);
            data.insert("type".into(), custom.tag().into());
            data.extend(custom.data().iter().map(|(k, v)| (k.clone(), v.clone())));
            Ok(ContentBlock::Other(data))
        }
    }
}

/// Text, JSON (as its text) and images: the blocks a `tool_result` may contain.
fn media_to_wire(b: &Block, place: &str) -> Result<ContentBlock, ProviderError> {
    match b {
        Block::Text(t) => Ok(ContentBlock::Text { text: t.text.clone() }),
        Block::Json(json) => Ok(ContentBlock::Text { text: json.value.to_string() }),
        Block::Image(img) => Ok(ContentBlock::Image {
            source: ImageSource::Base64 {
                media_type: img.media_type.clone(),
                data: img.data.clone(),
            },
        }),
        Block::ToolUse(_)
        | Block::ToolResult(_)
        | Block::Thinking(_)
        | Block::RedactedThinking(_)
        | Block::Custom(_) => Err(unsupported(b, place)),
    }
}

fn unsupported(b: &Block, place: &str) -> ProviderError {
    ProviderError::unsupported(format!(
        "Anthropic cannot represent a `{}` block in a {place}",
        b.tag()
    ))
}

/// `None` for [`ToolChoice::Auto`], the API's default.
fn wire_tool_choice(c: &ToolChoice) -> Option<WireToolChoice> {
    Some(match c {
        ToolChoice::Auto => return None,
        ToolChoice::Required => WireToolChoice::Any,
        ToolChoice::None => WireToolChoice::None,
        ToolChoice::Named(name) => WireToolChoice::Tool { name: name.clone() },
    })
}

impl Provider for Anthropic {
    fn model(&self) -> &str {
        &self.model
    }

    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        let wire = match self.build_wire(&request) {
            Ok(w) => w,
            Err(e) => return futures::stream::once(async { ProviderEvent::Error(e) }).boxed(),
        };
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let req_builder =
            self.client.post(&url).header("anthropic-version", ANTHROPIC_VERSION).json(&wire);
        let req_builder = match &self.credential {
            Credential::ApiKey(key) => req_builder.header("x-api-key", key),
            Credential::AuthToken(token) => req_builder.bearer_auth(token),
        };
        stream_reply(req_builder, Reply::default(), classify)
    }
}

/// Refines an error classified by status with what its `body` says: an `overloaded_error` is
/// `Overloaded` whatever the status, and a spend limit cannot be waited out.
fn classify(error: ProviderError, body: &str) -> ProviderError {
    match serde_json::from_str::<wire::ErrorResponse>(body) {
        Ok(r) if r.error.kind.as_deref() == Some("overloaded_error") => {
            error.with_kind(ProviderErrorKind::Overloaded)
        }
        Ok(r) if is_spend_limit(&r.error) => error.with_kind(ProviderErrorKind::Other),
        _ => error,
    }
}

#[cfg(test)]
mod properties;
#[cfg(test)]
mod tests;
