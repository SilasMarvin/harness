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

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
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
use serde_json::json;

use crate::streaming::Reply;
use crate::streaming::is_context_overflow;
use crate::streaming::is_spend_limit;
use crate::streaming::is_unreadable_media;
use crate::wire::ContentBlock;
use crate::wire::MediaSource;
use crate::wire::ToolChoice as WireToolChoice;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// A [`Provider`] for the Anthropic Messages API. Build one with [`Anthropic::builder`] or
/// [`AnthropicBuilder::from_env`].
///
/// Every [`ModelParams`] field is sent:
/// `disable_thinking` as `"thinking": {"type": "disabled"}`, `effort` as the `effort` of
/// `output_config`, beside what an `extra` entry of that name holds, and each other `extra` entry
/// as a top-level request field. The API has no effort `Minimal`, which is unsupported. An `extra`
/// key naming a field the provider already sets fails the call as unsupported.
///
/// The API answers a setting its model does not take with a 400, which fails the call. Newer models
/// refuse `disable_thinking`, any `temperature` but 1, and a `tool_choice` that forces a tool
/// ([`Required`](ToolChoice::Required) or [`Named`](ToolChoice::Named)); Anthropic's documentation
/// of each setting names them.
///
/// Reasoning marked as [another API's](harness_core::Thinking::api) is left out, and so is a
/// message that held nothing else. Any other [`Thinking`](Block::Thinking) block is sent as given.
/// The API rejects one without a signature with a 400, so where a history holds some that name no
/// API, drop or convert them in requests with `harness_middleware::LowerBlocks`.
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
/// Requests offer the model only the agent's own tools, and `extra` cannot add to `tools`. A model
/// that has tools the API runs all the same, such as those of an `mcp_servers` entry in `extra` or
/// of a gateway, may call one beside an agent's tool. The API then runs its tool after it has the
/// agent's results, and refuses a request with anything after them. This provider does not hold
/// back what follows, such as input that arrived meanwhile, so that call fails.
///
/// The system messages at the start of the history are sent in the request's `system` field. A
/// later one is sent where it is, as a message with the role `system`, after the user and tool
/// messages between the same two assistant messages: the API takes it only there. One with no such
/// message to follow is sent as a user message, unless the assistant message before it ends in the
/// result of a tool the API ran. Models that take no system messages among the others get them all
/// in `system`; [`AnthropicBuilder::system_messages_in_place`] says which those are.
///
/// Text blocks that are empty or only white space are left out, since the API rejects them, and so
/// are messages with nothing else in them. A request that ends in an assistant message, or holds
/// none, because a user message was left out is unsupported: the API would go on with that
/// assistant message as if it were the start of its reply.
///
/// # Images and documents
///
/// A user message and a tool result take an [`Image`](Block::Image) and a
/// [`Document`](Block::Document), each inline, at a URL, or in a file uploaded to the API
/// ([`Anthropic::API`]). An inline document is an `application/pdf`, or a `text/plain` in UTF-8.
/// A tool result with `is_error` set takes only text, so with either of them it is unsupported. For
/// what else the API's documents can do, such as citations, send a [`Custom`](Block::Custom) block
/// tagged `document` in the API's own form, which a user message takes.
///
/// # Preserved thinking
///
/// The signature of a thinking block covers what the model saw before it: `system`, `tools` and
/// every earlier message, thinking included. Newer models refuse a request in which any of it has
/// changed with a 400 that says "The block is bound to a different conversation". This provider
/// sends a history that only grows as a request that only grows, on any model that takes system
/// messages in place. A thinking block that follows text left out of its own message is left out as
/// well, since that text is part of what its signature covers.
///
/// What an application changes it has to answer for, such as other tools when an agent is resumed.
/// To go on with such a conversation, have the API drop the thinking that no longer fits, on every
/// later request of that conversation:
///
/// ```
/// # fn main() -> Result<(), harness_anthropic::BuildError> {
/// use harness_anthropic::Anthropic;
/// use harness_core::ModelParams;
/// use serde_json::json;
///
/// let provider = Anthropic::builder()
///     .api_key("key")
///     .model("your-model-id")
///     .max_tokens(4096)
///     .beta("thinking-binding-controls-2026-08-01")
///     .build()?;
/// let mut params = ModelParams::new();
/// params.extra.insert(
///     "thinking".into(),
///     json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
/// );
/// # Ok(())
/// # }
/// ```
///
/// The model loses the reasoning that is dropped, and a request whose prefix changes by mistake
/// succeeds as well, so leave the setting out of other conversations. Set to `"error"`, it makes
/// every model with preserved thinking refuse such a request, which suits a test.
///
/// # Tools
///
/// The API takes tool use ids of ASCII letters, digits, `_` and `-`. Any other character of an id,
/// as other providers give them, is sent as its code point in hexadecimal between two `_`, in the
/// call and in its result. A request in which that makes two ids the same is unsupported.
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
    system_in_place: bool,
    /// The `anthropic-beta` header.
    betas: Option<String>,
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
    /// The name of the API in [`Source::file`], for files uploaded to it, and in
    /// [`Thinking::api`](harness_core::Thinking::api).
    pub const API: &str = "anthropic";

    /// A builder with nothing set.
    pub fn builder() -> AnthropicBuilder {
        AnthropicBuilder::default()
    }

    pub(crate) fn build_wire(&self, req: &ModelRequest) -> Result<wire::Request, ProviderError> {
        check_temperature(&req.params)?;
        let (system, messages) = split_messages(
            &without_foreign_reasoning(&req.messages, Self::API),
            self.system_in_place,
        )?;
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
    match params.effort {
        None => {}
        Some(Effort::Minimal) => {
            return Err(ProviderError::unsupported("Anthropic has no effort `minimal`"));
        }
        Some(effort) => {
            let config = extra.entry("output_config").or_insert_with(|| json!({}));
            let Some(config) = config.as_object_mut() else {
                return Err(ProviderError::unsupported(
                    "ModelParams::effort is sent in `output_config`, and the ModelParams::extra \
                     key `output_config` is not an object",
                ));
            };
            if config.insert("effort".into(), effort.as_str().into()).is_some() {
                return Err(ProviderError::unsupported(
                    "ModelParams::effort and the ModelParams::extra key `output_config` both set \
                     `effort`",
                ));
            }
        }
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
    messages[turn_start..]
        .iter()
        .find(|m| m.role == wire::Role::Assistant)
        .is_none_or(|m| m.content.first().is_some_and(is_thinking))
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
    system_in_place: Option<bool>,
    betas: Vec<String>,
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

    /// Whether a system message after the first user message is sent where it is, instead of in the
    /// request's `system` field with the ones at the start.
    ///
    /// By default the name of the model decides. A Claude model takes such messages unless it is
    /// older than Opus 4.8, Sonnet 5.5 and Haiku 5.5, or is Mythos Preview. A name without
    /// `claude-` in it is taken for a model that does not. Set it for a proxy or a platform where
    /// the name says something else.
    ///
    /// In the `system` field, a new system message changes what comes before every thinking block
    /// of the conversation, which a model with preserved thinking refuses; see
    /// [`Anthropic`](Anthropic#preserved-thinking).
    pub fn system_messages_in_place(mut self, in_place: bool) -> Self {
        self.system_in_place = Some(in_place);
        self
    }

    /// Send `beta` in the `anthropic-beta` header of every request, with any added before.
    pub fn beta(mut self, beta: impl Into<String>) -> Self {
        self.betas.push(beta.into());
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
            system_in_place: self.system_in_place.unwrap_or_else(|| takes_system_messages(&model)),
            model,
            max_tokens,
            betas: (!self.betas.is_empty()).then(|| self.betas.join(",")),
        })
    }
}

/// Whether the model named `model` takes messages with the role `system` among the others.
fn takes_system_messages(model: &str) -> bool {
    let Some((_, name)) = model.split_once("claude-") else { return false };
    let mut parts = name.split(|c: char| !c.is_ascii_alphanumeric());
    let first = match parts.next() {
        Some("opus") => (4, 8),
        Some("sonnet" | "haiku") => (5, 5),
        Some("mythos") if name.starts_with("mythos-preview") => return false,
        // Before the families came first in a name: `claude-3-5-sonnet`, `claude-2.1`, `claude-v2`.
        Some(part) => {
            return !(part == "instant" || part.trim_start_matches('v').parse::<u32>().is_ok());
        }
        None => return true,
    };
    // Dates have more digits than versions: `claude-opus-4-20250514`.
    let mut number = || parts.next().filter(|p| p.len() <= 2).and_then(|p| p.parse::<u32>().ok());
    match number() {
        Some(major) => (major, number().unwrap_or(0)) >= first,
        None => true,
    }
}

/// The `system` string and the wire messages.
///
/// System messages before the first other message are joined with blank lines into the `system`
/// string, and so are the later ones unless `system_in_place`. Tool results travel in user
/// messages, since the API has no tool role. Consecutive same-role messages are sent as they are;
/// the API merges them into one turn. Blank text is omitted, since the API rejects it, and so are
/// messages left without blocks.
fn split_messages(
    messages: &[Arc<Message>],
    system_in_place: bool,
) -> Result<(Option<String>, Vec<wire::Message>), ProviderError> {
    let ids = ToolUseIds::new(messages)?;
    let mut system_chunks: Vec<String> = Vec::new();
    let mut wire_messages: Vec<wire::Message> = Vec::with_capacity(messages.len());
    // System messages since the last assistant message. They follow every user message up to the
    // next one: the API takes them only before an assistant message or at the end.
    let mut held: Vec<wire::Message> = Vec::new();
    // Whether a user message was left out after the last one kept.
    let mut user_left_out = false;
    for m in messages {
        let role = match m.role {
            Role::System => wire::Role::System,
            Role::User | Role::Tool => wire::Role::User,
            Role::Assistant => wire::Role::Assistant,
        };
        let place = format!("{} message", role_name(m.role));
        let mut content = Vec::with_capacity(m.content.len());
        let mut text_left_out = false;
        for b in &m.content {
            if !belongs(b, m.role) {
                return Err(unsupported(b, &place));
            }
            let block = block_to_wire(b, &place, &ids)?;
            if is_blank_text(&block) {
                text_left_out = true;
            } else if !(text_left_out && is_thinking(&block)) {
                content.push(block);
            }
        }
        if content.is_empty() {
            user_left_out |= role == wire::Role::User;
            continue;
        }
        match role {
            wire::Role::System if system_in_place && !wire_messages.is_empty() => {
                held.push(wire::Message { role, content });
            }
            wire::Role::System => {
                system_chunks.extend(content.into_iter().filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                }))
            }
            wire::Role::User | wire::Role::Assistant => {
                if role == wire::Role::Assistant {
                    place_system_messages(&mut wire_messages, &mut held);
                }
                user_left_out = false;
                wire_messages.push(wire::Message { role, content });
            }
        }
    }
    place_system_messages(&mut wire_messages, &mut held);
    if user_left_out && wire_messages.last().is_none_or(|m| m.role == wire::Role::Assistant) {
        return Err(ProviderError::unsupported(
            "Anthropic cannot represent a user message with no text but white space at the end of \
             a request",
        ));
    }
    let system = if system_chunks.is_empty() { None } else { Some(system_chunks.join("\n\n")) };
    Ok((system, wire_messages))
}

/// Moves the `held` system messages to the end of `messages`. The API takes them only after a user
/// message or a tool result of its own; elsewhere they become user messages.
fn place_system_messages(messages: &mut Vec<wire::Message>, held: &mut Vec<wire::Message>) {
    let role = match messages.last() {
        Some(m) if m.role == wire::Role::Assistant && !ends_in_server_tool_result(m) => {
            wire::Role::User
        }
        _ => wire::Role::System,
    };
    messages.extend(held.drain(..).map(|m| wire::Message { role, ..m }));
}

/// Whether the last block of `m` is the result of a tool the API ran, such as
/// `web_search_tool_result`.
fn ends_in_server_tool_result(m: &wire::Message) -> bool {
    let Some(ContentBlock::Other(block)) = m.content.last() else { return false };
    block["type"].as_str().is_some_and(|kind| kind.ends_with("_tool_result"))
}

/// The ids tool uses are sent with, where they differ from the ones in the history.
struct ToolUseIds<'a>(HashMap<&'a str, String>);

impl<'a> ToolUseIds<'a> {
    fn new(messages: &'a [Arc<Message>]) -> Result<Self, ProviderError> {
        let used: HashSet<&str> = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                Block::ToolUse(tool_use) => Some(tool_use.id.as_str()),
                Block::ToolResult(result) => Some(result.id.as_str()),
                _ => None,
            })
            .collect();
        let mut sent = HashMap::new();
        let mut taken: HashSet<String> = HashSet::new();
        for id in &used {
            let escaped = escape_tool_use_id(id);
            if escaped == *id {
                continue;
            }
            if used.contains(escaped.as_str()) || !taken.insert(escaped.clone()) {
                return Err(ProviderError::unsupported(format!(
                    "the tool use id `{id}` holds characters Anthropic does not take, and \
                     `{escaped}`, which would stand for it, is another call's"
                )));
            }
            sent.insert(*id, escaped);
        }
        Ok(Self(sent))
    }

    fn sent(&self, id: &str) -> String {
        self.0.get(id).map_or(id, String::as_str).to_string()
    }
}

/// `id` as the API takes it: `^[a-zA-Z0-9_-]+$`. The same for the same id in every request, since
/// a thinking block is bound to the calls before it.
fn escape_tool_use_id(id: &str) -> String {
    if id.is_empty() {
        return "_".into();
    }
    let mut escaped = String::with_capacity(id.len());
    for c in id.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
            escaped.push(c);
        } else {
            escaped.push_str(&format!("_{:x}_", u32::from(c)));
        }
    }
    escaped
}

/// Whether a message from `role` may hold `b`. The API takes tool results from the user, so it
/// would read a tool message's other blocks as the user's words.
fn belongs(b: &Block, role: Role) -> bool {
    match b {
        Block::Text(_) => role != Role::Tool,
        Block::Json(_) | Block::Image(_) | Block::Document(_) | Block::Custom(_) => {
            matches!(role, Role::User | Role::Assistant)
        }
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

fn is_thinking(b: &ContentBlock) -> bool {
    matches!(b, ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. })
}

/// What a failed tool result with no content of its own says.
const FAILED: &str = "The tool failed without a message.";

fn block_to_wire(b: &Block, place: &str, ids: &ToolUseIds) -> Result<ContentBlock, ProviderError> {
    match b {
        Block::Text(_) | Block::Json(_) | Block::Image(_) | Block::Document(_) => {
            media_to_wire(b, place)
        }
        Block::ToolResult(tr) => {
            let mut content = tr
                .content
                .iter()
                .map(|b| media_to_wire(b, "tool result"))
                .collect::<Result<Vec<_>, _>>()?;
            content.retain(|b| !is_blank_text(b));
            if tr.is_error {
                let media = |b: &&Block| matches!(b, Block::Image(_) | Block::Document(_));
                if let Some(media) = tr.content.iter().find(media) {
                    return Err(ProviderError::unsupported(format!(
                        "Anthropic cannot represent an `{}` block in a failed tool result; \
                         rewrite it with `harness_middleware::LowerBlocks`",
                        media.tag()
                    )));
                }
                if content.is_empty() {
                    content.push(ContentBlock::Text { text: FAILED.into() });
                }
            }
            Ok(ContentBlock::ToolResult {
                tool_use_id: ids.sent(&tr.id),
                is_error: tr.is_error,
                content,
            })
        }
        Block::ToolUse(tu) => Ok(ContentBlock::ToolUse {
            id: ids.sent(&tu.id),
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

/// Text, JSON (as its text), images and documents: the blocks a `tool_result` may contain.
fn media_to_wire(b: &Block, place: &str) -> Result<ContentBlock, ProviderError> {
    match b {
        Block::Text(t) => Ok(ContentBlock::Text { text: t.text.clone() }),
        Block::Json(json) => Ok(ContentBlock::Text { text: json.value.to_string() }),
        Block::Image(image) => Ok(ContentBlock::Image {
            source: match &image.source {
                Source::Inline { media_type, data } => {
                    MediaSource::Base64 { media_type: media_type.clone(), data: data.clone() }
                }
                source => source_to_wire(source, b)?,
            },
        }),
        Block::Document(document) => Ok(ContentBlock::Document {
            title: document.title.clone(),
            source: document_to_wire(&document.source, b)?,
        }),
        Block::ToolUse(_)
        | Block::ToolResult(_)
        | Block::Thinking(_)
        | Block::RedactedThinking(_)
        | Block::Custom(_) => Err(unsupported(b, place)),
    }
}

/// The `source` of `b`, a document. The API takes a PDF's bytes as they are, and plain text as
/// text.
fn document_to_wire(source: &Source, b: &Block) -> Result<MediaSource, ProviderError> {
    let Source::Inline { media_type, data } = source else { return source_to_wire(source, b) };
    let media_type = media_type.clone();
    match media_type.as_str() {
        "application/pdf" => Ok(MediaSource::Base64 { media_type, data: data.clone() }),
        "text/plain" => match STANDARD.decode(data).map(String::from_utf8) {
            Ok(Ok(data)) => Ok(MediaSource::Text { media_type, data }),
            _ => Err(ProviderError::unsupported("a `text/plain` document is not UTF-8 in base64")),
        },
        _ => Err(unsupported_source("Anthropic", b, source)),
    }
}

/// A `source` of `b` that is not inline.
fn source_to_wire(source: &Source, b: &Block) -> Result<MediaSource, ProviderError> {
    match source {
        Source::Url { url, .. } => Ok(MediaSource::Url { url: url.clone() }),
        Source::File { api, file_id } if api == Anthropic::API => {
            Ok(MediaSource::File { file_id: file_id.clone() })
        }
        Source::File { .. } | Source::Inline { .. } | Source::Reference { .. } => {
            Err(unsupported_source("Anthropic", b, source))
        }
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
        let req_builder = match &self.betas {
            Some(betas) => req_builder.header("anthropic-beta", betas),
            None => req_builder,
        };
        let req_builder = match &self.credential {
            Credential::ApiKey(key) => req_builder.header("x-api-key", key),
            Credential::AuthToken(token) => req_builder.bearer_auth(token),
        };
        stream_reply(req_builder, Reply::default(), classify)
    }
}

/// Refines an error classified by status with what its `body` says: an `overloaded_error` is
/// `Overloaded` whatever the status, a spend limit cannot be waited out, a request that holds more
/// than the model takes at once is a `ContextOverflow`, and an image or a document that is damaged,
/// locked or too large by itself is `UnreadableMedia`.
fn classify(error: ProviderError, body: &str) -> ProviderError {
    let Ok(wire::ErrorResponse { error: sent, .. }) = serde_json::from_str(body) else {
        return error;
    };
    let error = error.with_code(sent.kind.as_deref().unwrap_or_default());
    if sent.kind.as_deref() == Some("overloaded_error") {
        error.with_kind(ProviderErrorKind::Overloaded)
    } else if is_spend_limit(&sent) {
        error.with_kind(ProviderErrorKind::Other)
    } else if is_context_overflow(&sent) {
        error.with_kind(ProviderErrorKind::ContextOverflow)
    } else if is_unreadable_media(&sent) {
        error.with_kind(ProviderErrorKind::UnreadableMedia)
    } else {
        error
    }
}

#[cfg(test)]
mod properties;
#[cfg(test)]
mod tests;
