use std::sync::Arc;
use std::sync::Weak;

use futures::stream::BoxStream;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

use crate::content::Message;

/// Why the model stopped generating. Serializes as the string [`as_str`](Self::as_str) returns,
/// except that an [`Other`](Self::Other) holding another variant's name, such as `end_turn`,
/// serializes as `{"other": "end_turn"}`, so every value reads back as itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its reply.
    EndTurn,
    /// The model stopped to have its tool uses answered.
    ToolUse,
    /// The reply hit the output token limit.
    MaxTokens,
    /// The reply hit one of [`ModelParams::stop_sequences`].
    StopSequence,
    /// The model declined to answer.
    Refusal,
    /// The reply was cut off because the context window was full.
    #[serde(rename = "model_context_window_exceeded")]
    ContextOverflow,
    /// The provider paused a long-running turn; calling the model again with the paused message
    /// in history resumes it.
    Pause,
    /// An interrupt stopped the model while it streamed this reply. The reply holds the text
    /// streamed until then. Providers never report it.
    Interrupted,
    /// A stop reason this crate has no variant for, verbatim from the provider.
    #[serde(untagged, with = "other_stop")]
    Other(String),
}

/// [`StopReason::Other`] as its string, or as `{"other": string}` when the string alone would read
/// back as another variant.
mod other_stop {
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serialize;
    use serde::Serializer;
    use serde::de::IntoDeserializer;
    use serde::de::value::Error;

    use super::StopReason;

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Wire<S> {
        Plain(S),
        Marked { other: S },
    }

    pub(super) fn serialize<S: Serializer>(stop: &str, ser: S) -> Result<S::Ok, S::Error> {
        let plain: Result<_, Error> = StopReason::deserialize(stop.into_deserializer());
        match plain {
            Ok(StopReason::Other(_)) => Wire::Plain(stop),
            _ => Wire::Marked { other: stop },
        }
        .serialize(ser)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
        Wire::deserialize(de).map(|(Wire::Plain(stop) | Wire::Marked { other: stop })| stop)
    }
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
            StopReason::ContextOverflow => "model_context_window_exceeded",
            StopReason::Pause => "pause",
            StopReason::Interrupted => "interrupted",
            StopReason::Other(s) => s,
        }
    }
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Live streaming deltas. They drive [`TextDelta`](crate::event::TextDelta),
/// [`ThinkingDelta`](crate::event::ThinkingDelta) and
/// [`ToolInputDelta`](crate::event::ToolInputDelta) events and are never stored in history; the
/// final content arrives in `ProviderEvent::Done`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delta {
    /// A piece of reply text.
    Text(String),
    /// A piece of reasoning text.
    Thinking(String),
    /// A non-empty piece of a tool use's input. In order, a tool use's pieces concatenate to the
    /// JSON text the model wrote, which need not be valid until it is complete.
    ToolInput {
        /// The tool use's id, as in its [`ToolUse`](crate::ToolUse).
        tool_use: String,
        /// The tool's name.
        name: String,
        /// The piece of JSON text.
        json: String,
    },
}

/// One item of a [`Provider::complete`] stream. The first `Done` or `Error` ends the call.
#[derive(Clone, Debug)]
pub enum ProviderEvent {
    /// Streaming progress.
    Delta(Delta),
    /// What the call has used so far, in place of any earlier report. An attempt that fails or is
    /// stopped is recorded as having used what this last said, so report it as soon as the API
    /// does.
    Usage(Usage),
    /// The complete reply.
    Done {
        /// The reply's blocks.
        content: crate::content::Content,
        /// Why the model stopped.
        stop: StopReason,
        /// Tokens the call used, in place of any [`Usage`](Self::Usage) reported before.
        usage: Usage,
    },
    /// The call failed.
    Error(ProviderError),
}

/// What went wrong in a [`ProviderError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// The request does not fit the model's context window. A shorter history may.
    ContextOverflow,
    /// The model cannot read an image or a document in the request: it is damaged, locked, or of a
    /// type the model does not take. Every request that holds it fails, and one without it may
    /// succeed. The error does not say which one it is. A file that could not be fetched from its
    /// URL may be fine, so that is an [`InvalidRequest`](Self::InvalidRequest), as is any failure
    /// the API does not tell apart from others.
    UnreadableMedia,
    /// The provider failed internally.
    Server,
    /// The connection failed.
    Transport,
    /// The response stream was malformed or reported an error mid-stream.
    Stream,
    /// The request or response holds something the provider cannot represent.
    Unsupported,
    /// Anything else. A kind that a later build journaled reads as this too.
    #[serde(other)]
    Other,
}

impl ProviderErrorKind {
    /// Whether an identical request may succeed later: it is [`RateLimited`](Self::RateLimited),
    /// [`Overloaded`](Self::Overloaded), [`Server`](Self::Server) or
    /// [`Transport`](Self::Transport).
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::RateLimited | Self::Overloaded | Self::Server | Self::Transport)
    }
}

/// A failed model call. Its text ([`Display`](std::fmt::Display), and `Debug`) leaves out
/// [`detail`](Self::detail), which may quote the conversation: the text of the error an agent
/// finishes with is journaled.
#[derive(Clone)]
pub struct ProviderError {
    /// What went wrong.
    pub kind: ProviderErrorKind,
    /// HTTP status of the failed response, when there was one.
    pub status: Option<u16>,
    /// What happened, in the words of the provider implementation. It becomes part of the error's
    /// text, so what the API sent belongs in [`detail`](Self::with_detail) instead.
    pub message: String,
    /// How long the provider asked to wait before another attempt, if it said. An earlier attempt
    /// is likely to fail the same way. It does not make the error
    /// [retryable](Self::is_retryable).
    pub retry_after: Option<std::time::Duration>,
    sent: Option<Box<Sent>>,
}

/// What the API sent with an error.
#[derive(Clone, Default)]
struct Sent {
    code: Option<String>,
    request_id: Option<String>,
    detail: Option<String>,
}

impl ProviderError {
    /// [`detail`](Self::detail) is cut to this many bytes.
    pub const MAX_DETAIL_LEN: usize = 2000;

    /// An error of `kind`.
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self { kind, status: None, message: message.into(), retry_after: None, sent: None }
    }

    /// Whether an identical request may succeed later, which its
    /// [kind](ProviderErrorKind::is_retryable) says.
    pub fn is_retryable(&self) -> bool {
        self.kind.is_retryable()
    }

    /// What the API sent with the error, such as the body of the response. It may quote the
    /// request, so the error's text and the journal leave it out; log it only where the
    /// conversation may go.
    pub fn detail(&self) -> Option<&str> {
        self.sent.as_ref()?.detail.as_deref()
    }

    /// The API's own name for the error, such as `invalid_request_error`.
    pub fn code(&self) -> Option<&str> {
        self.sent.as_ref()?.code.as_deref()
    }

    /// The API's id for the request, which its support can look up.
    pub fn request_id(&self) -> Option<&str> {
        self.sent.as_ref()?.request_id.as_deref()
    }

    fn sent(&mut self) -> &mut Sent {
        self.sent.get_or_insert_default()
    }

    /// The same error with `detail`, cut to [`MAX_DETAIL_LEN`](Self::MAX_DETAIL_LEN). Blank text
    /// changes nothing.
    pub fn with_detail(mut self, detail: &str) -> Self {
        let detail = detail.trim();
        if !detail.is_empty() {
            self.sent().detail = Some(truncate(detail, Self::MAX_DETAIL_LEN));
        }
        self
    }

    /// The same error with the API's `code` for it, unless that is something other than a name: up
    /// to 128 ASCII letters, digits, `_`, `-`, `.` and `:`.
    pub fn with_code(mut self, code: &str) -> Self {
        if is_name(code) {
            self.sent().code = Some(code.into());
        }
        self
    }

    /// The same error with the API's `id` for the request, under the same condition as
    /// [`with_code`](Self::with_code).
    pub fn with_request_id(mut self, id: &str) -> Self {
        if is_name(id) {
            self.sent().request_id = Some(id.into());
        }
        self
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

    /// A non-success HTTP response, classified by status, with `body` as its
    /// [`detail`](Self::detail).
    pub fn http(status: u16, body: &str) -> Self {
        let kind = match status {
            429 => ProviderErrorKind::RateLimited,
            529 => ProviderErrorKind::Overloaded,
            401 | 403 => ProviderErrorKind::Auth,
            400 | 404 | 413 | 422 => ProviderErrorKind::InvalidRequest,
            500..=599 => ProviderErrorKind::Server,
            _ => ProviderErrorKind::Other,
        };
        Self { status: Some(status), ..Self::new(kind, format!("http {status}")) }.with_detail(body)
    }

    /// The same error reclassified as `kind`.
    pub fn with_kind(self, kind: ProviderErrorKind) -> Self {
        Self { kind, ..self }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.kind)?;
        if self.is_retryable() {
            f.write_str(" (retryable)")?;
        }
        write!(f, ": {}", self.message)?;
        match (self.code(), self.request_id()) {
            (Some(code), Some(id)) => write!(f, " ({code}, request {id})"),
            (Some(code), None) => write!(f, " ({code})"),
            (None, Some(id)) => write!(f, " (request {id})"),
            (None, None) => Ok(()),
        }
    }
}

impl std::fmt::Debug for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = self.detail().map(|detail| format!("<{} bytes>", detail.len()));
        f.debug_struct("ProviderError")
            .field("kind", &self.kind)
            .field("status", &self.status)
            .field("message", &self.message)
            .field("code", &self.code())
            .field("request_id", &self.request_id())
            .field("retry_after", &self.retry_after)
            .field("detail", &detail)
            .finish()
    }
}

impl std::error::Error for ProviderError {}

fn is_name(text: &str) -> bool {
    let named = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':');
    (1..=128).contains(&text.len()) && text.bytes().all(named)
}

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
    /// How many of `cache_creation_input_tokens` were written to be kept for an hour, which a
    /// provider may charge more for than its default. 0 if the provider does not say.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_creation_1h_input_tokens: u64,
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes a reference")]
fn is_zero(count: &u64) -> bool {
    *count == 0
}

impl Usage {
    /// Every input token, cached or not, saturating at `u64::MAX`.
    pub fn total_input(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.cache_creation_input_tokens)
    }

    /// Every input token, cached or not, plus output, saturating at `u64::MAX`.
    pub fn total(&self) -> u64 {
        self.total_input().saturating_add(self.output_tokens)
    }
}

/// What model calls have used: one agent's, as [`AgentHandle::usage`](crate::AgentHandle::usage)
/// reports them, or those a journal recorded, as [`usage`](crate::usage) reads them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsage {
    /// Model calls that returned a reply.
    pub model_calls: u64,
    /// The token counts of those calls and of the attempts recorded as
    /// [discarded](crate::event::ModelAttemptDiscarded), summed field by field, each saturating at
    /// `u64::MAX`.
    pub tokens: Usage,
    /// Attempts that ended before the provider had said all they used. `tokens` is what was used
    /// if this is 0, and otherwise the least that was.
    #[serde(default)]
    pub partial_attempts: u64,
}

impl AgentUsage {
    /// Count a model call that returned a reply.
    pub(crate) fn add_call(&mut self, usage: Usage) {
        self.model_calls = self.model_calls.saturating_add(1);
        self.add_tokens(usage);
    }

    /// Count an attempt that was discarded.
    pub(crate) fn add_attempt(&mut self, usage: Usage, partial: bool) {
        self.partial_attempts = self.partial_attempts.saturating_add(u64::from(partial));
        self.add_tokens(usage);
    }

    fn add_tokens(&mut self, usage: Usage) {
        let tokens = &mut self.tokens;
        tokens.input_tokens = tokens.input_tokens.saturating_add(usage.input_tokens);
        tokens.output_tokens = tokens.output_tokens.saturating_add(usage.output_tokens);
        tokens.cache_read_input_tokens =
            tokens.cache_read_input_tokens.saturating_add(usage.cache_read_input_tokens);
        tokens.cache_creation_input_tokens =
            tokens.cache_creation_input_tokens.saturating_add(usage.cache_creation_input_tokens);
        tokens.cache_creation_1h_input_tokens = tokens
            .cache_creation_1h_input_tokens
            .saturating_add(usage.cache_creation_1h_input_tokens);
    }
}

/// What an agent's model calls have used, and what its own and its descendants' have, counted
/// into each ancestor it was spawned under in this run.
pub(crate) struct UsageMeter {
    own: Mutex<AgentUsage>,
    with_descendants: Mutex<AgentUsage>,
    /// The ancestors' meters, nearest first. One goes with its agent and the last handle to read
    /// it.
    ancestors: Vec<Weak<UsageMeter>>,
}

impl UsageMeter {
    /// A meter that also counts into `parent`'s descendants, and those of `parent`'s ancestors.
    pub(crate) fn new(parent: Option<&Arc<UsageMeter>>) -> Self {
        let zero = || Mutex::new(AgentUsage::default());
        let ancestors = parent.map_or_else(Vec::new, |parent| {
            // Only those that something can still read, so that a long line of agents which each
            // spawn the next does not add up.
            let above = parent.ancestors.iter().filter(|meter| meter.strong_count() > 0);
            std::iter::once(Arc::downgrade(parent)).chain(above.cloned()).collect()
        });
        Self { own: zero(), with_descendants: zero(), ancestors }
    }

    /// Count what `add` adds.
    pub(crate) fn count(&self, add: impl Fn(&mut AgentUsage)) {
        add(&mut self.own.lock());
        add(&mut self.with_descendants.lock());
        for ancestor in self.ancestors.iter().filter_map(Weak::upgrade) {
            add(&mut ancestor.with_descendants.lock());
        }
    }

    pub(crate) fn own(&self) -> AgentUsage {
        *self.own.lock()
    }

    pub(crate) fn with_descendants(&self) -> AgentUsage {
        *self.with_descendants.lock()
    }
}

/// Whether and which tools the model must call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolChoice {
    /// Nothing is sent, so the provider's default applies.
    #[default]
    Auto,
    /// The model must call at least one tool. Some models refuse this, and the call then fails.
    Required,
    /// The model must not call tools.
    None,
    /// The model must call the named tool. Models that refuse [`Required`](Self::Required) refuse
    /// this too.
    Named(String),
}

/// How much a model thinks before and between what it says. APIs and models each have some of the
/// levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effort {
    /// `minimal`
    Minimal,
    /// `low`
    Low,
    /// `medium`
    Medium,
    /// `high`
    High,
    /// `xhigh`
    XHigh,
    /// `max`
    Max,
}

impl Effort {
    /// The name APIs give the level, such as `xhigh`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Per-agent model settings. `None`, `false` and empty fields, and [`ToolChoice::Auto`], leave the
/// provider's default. Set fields directly or chain the methods named after them
/// (`stop_sequence` adds one entry to `stop_sequences`):
///
/// ```
/// use harness_core::ModelParams;
///
/// let params = ModelParams::new().temperature(0.2).disable_thinking();
/// assert!(params.disable_thinking);
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelParams {
    /// Sampling temperature. Some models refuse any but their default, and the call then fails.
    pub temperature: Option<f32>,
    /// Stop sequences.
    pub stop_sequences: Vec<String>,
    /// Tool choice.
    pub tool_choice: ToolChoice,
    /// Turn the model's thinking (reasoning) off. Each provider sends it as its own request field,
    /// and fails the call as unsupported when it cannot, or when `extra` sets that field too. Some
    /// models refuse to have it turned off, and the call then fails.
    pub disable_thinking: bool,
    /// How much the model thinks. Each provider sends it as its own request field, and fails the
    /// call as unsupported when its API has no such level, or when `extra` sets that field too. A
    /// model may refuse a level its API has, and the call then fails: no level is replaced by
    /// another. A change of it between two calls may lose the prompt cache.
    pub effort: Option<Effort>,
    /// Provider-specific request fields, merged into the request body. They belong to the agent,
    /// not to a provider: a middleware that sends the request to a different provider (a
    /// fallback, say) sends these fields too, so it should rewrite them for that provider.
    pub extra: Map<String, Value>,
}

impl ModelParams {
    /// Params that leave every provider default.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sample at `temperature`; see [`temperature`](Self#structfield.temperature).
    pub fn temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Add the stop sequence `sequence`.
    pub fn stop_sequence(mut self, sequence: impl Into<String>) -> Self {
        self.stop_sequences.push(sequence.into());
        self
    }

    /// Use `choice`.
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.tool_choice = choice;
        self
    }

    /// Turn the model's thinking off; see [`disable_thinking`](Self#structfield.disable_thinking).
    pub fn disable_thinking(mut self) -> Self {
        self.disable_thinking = true;
        self
    }

    /// Think as much as `effort`; see [`effort`](Self#structfield.effort).
    pub fn effort(mut self, effort: Effort) -> Self {
        self.effort = Some(effort);
        self
    }

    /// Set the provider-specific request field `key` to `value`.
    pub fn extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra.insert(key.into(), value);
        self
    }
}

/// A tool as described to the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSpec {
    /// The tool's name.
    pub name: String,
    /// What the tool does and when to use it.
    pub description: String,
    /// JSON Schema for the tool's input. In a [`ToolSet`](crate::ToolSet)'s specs, it has
    /// `"type": "object"` if the tool's own schema had no `type` at its root.
    pub input_schema: Value,
}

/// Everything a provider needs for one model call.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelRequest {
    /// The conversation so far.
    pub messages: Vec<Arc<Message>>,
    /// Tools the model may call. A spec added here, outside a [`ToolSet`](crate::ToolSet), needs
    /// a schema whose root is `"type": "object"`.
    pub tools: Vec<ToolSpec>,
    /// Model settings.
    pub params: ModelParams,
}

/// A model backend, configured with one model and its output limit: a different model or limit
/// is a different provider.
///
/// # What a reply must hold
///
/// The content of [`ProviderEvent::Done`] becomes an assistant message of the agent's history. The
/// agent runs its tool uses and sends the message back in later requests. Core fails the call,
/// journaling nothing, if two tool uses of the content share an id, if it holds a
/// [`ToolResult`](crate::ToolResult), or if it nests more than 127 levels deep. The provider must
/// guarantee what only it can check, and fail the call with a [`ProviderEvent::Error`] otherwise:
///
/// - The content has nothing the provider would refuse in an assistant message of a later request.
/// - Each [`ToolUse`](crate::ToolUse) has a name and an id that is not empty.
/// - No tool use was cut off. When the model was stopped before it finished, as by the output token
///   limit, its last call may lack arguments even if what arrived is valid JSON, so such a reply
///   holds no tool use that may be incomplete.
/// - A tool use's `input` is a JSON object. Arguments the model finished that are not one are kept
///   as a JSON string of the text it wrote, which fails the call and shows the model its mistake.
///   The provider must then accept that input in a request, in a form its API takes.
/// - The reply is whole. A response that ends early is an error, never a shorter reply.
pub trait Provider: Send + Sync {
    /// The model every request is sent to.
    fn model(&self) -> &str;

    /// Stream the model's reply to `request`, until a [`ProviderEvent::Done`] or a
    /// [`ProviderEvent::Error`]. Core reads nothing after the first of either: it drops the stream,
    /// so one that stays open holds nothing up. Dropping it before then abandons the call.
    ///
    /// The provider sets [`Thinking::api`](crate::Thinking::api) of the reasoning it returns, and
    /// leaves reasoning with another out of its requests, along with a message that held nothing
    /// else.
    fn complete(&self, request: ModelRequest) -> BoxStream<'static, ProviderEvent>;
}

#[cfg(test)]
mod tests {
    use hegel::TestCase;
    use hegel::generators as gs;
    use serde_json::json;

    use super::*;

    const NAMED: [StopReason; 7] = [
        StopReason::EndTurn,
        StopReason::ToolUse,
        StopReason::MaxTokens,
        StopReason::StopSequence,
        StopReason::Refusal,
        StopReason::Pause,
        StopReason::Interrupted,
    ];

    fn round_trip(stop: &StopReason) -> StopReason {
        serde_json::from_str(&serde_json::to_string(stop).unwrap()).unwrap()
    }

    #[test]
    fn an_errors_text_leaves_out_its_detail() {
        let error = ProviderError::http(400, " the prompt \n")
            .with_code("invalid_request_error")
            .with_request_id("req_1");
        assert_eq!(error.detail(), Some("the prompt"));
        let shown = "InvalidRequest: http 400 (invalid_request_error, request req_1)";
        assert_eq!(error.to_string(), shown);
        assert!(!format!("{error:?}").contains("prompt"), "{error:?}");
        assert_eq!(ProviderError::http(400, " \n").detail(), None);
        let long = "é".repeat(ProviderError::MAX_DETAIL_LEN);
        let error = ProviderError::http(400, &long);
        let kept = error.detail().unwrap().strip_suffix('…').unwrap();
        assert!(kept.len() <= ProviderError::MAX_DETAIL_LEN && long.starts_with(kept));
    }

    #[test]
    fn a_code_that_is_not_a_name_is_left_out() {
        for not_a_name in ["", "the prompt", "a\nb", "é", &"x".repeat(129)] {
            let error =
                ProviderError::stream("s").with_code(not_a_name).with_request_id(not_a_name);
            assert_eq!((error.code(), error.request_id()), (None, None), "{not_a_name:?}");
        }
    }

    #[test]
    fn an_other_holding_a_variants_name_reads_back_as_other() {
        for named in NAMED {
            assert_eq!(serde_json::to_value(&named).unwrap(), json!(named.as_str()));
            assert_eq!(round_trip(&named), named);
            let other = StopReason::Other(named.as_str().into());
            assert_eq!(serde_json::to_value(&other).unwrap(), json!({"other": named.as_str()}));
            assert_eq!(round_trip(&other), other);
        }
    }

    #[hegel::test]
    fn every_other_reads_back_as_itself(tc: TestCase) {
        let stop = StopReason::Other(tc.draw(gs::text()));
        assert_eq!(round_trip(&stop), stop);
    }
}
