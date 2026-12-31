//! Wire types for the Anthropic Messages API.
//!
//! These match the public Messages API surface (see <https://docs.anthropic.com/en/api/messages>).
//! They are kept crate-private; the adapter converts between them and the harness-core
//! `Content` / `Block` types.

use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

/// Top-level Messages API request body.
#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub model: String,
    pub max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub system: Option<String>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub temperature: Option<f32>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub stop_sequences: Vec<String>,
    /// Further top-level fields, from `ModelParams::extra`. None may be named in [`Self::FIELDS`].
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Request {
    /// Every field this type serializes other than `extra`.
    pub const FIELDS: &[&str] = &[
        "model",
        "max_tokens",
        "system",
        "messages",
        "tools",
        "temperature",
        "stream",
        "tool_choice",
        "stop_sequences",
    ];
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

/// The roles the Messages API accepts in `messages`. Only some models take `system`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// `tool_choice` is an object with a `type` discriminator: `{"type": "any"}`,
/// `{"type": "none"}`, or `{"type": "tool", "name": "..."}`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    Any,
    None,
    Tool { name: String },
}

/// A block within a user/assistant message (and recursively inside `tool_result.content`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        source: MediaSource,
    },
    Document {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        title: Option<String>,
        source: MediaSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(default)]
        is_error: bool,
        content: Vec<ContentBlock>,
    },
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    /// Any other block, as its JSON object with the `type` tag. A block whose tag is in
    /// [`Self::TAGS`] but whose fields do not match also lands here.
    #[serde(untagged)]
    Other(Map<String, Value>),
}

impl ContentBlock {
    /// The tag of every variant but `Other`.
    pub const TAGS: &[&str] =
        &["text", "image", "document", "tool_use", "tool_result", "thinking", "redacted_thinking"];
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MediaSource {
    Base64 {
        media_type: String,
        data: String,
    },
    /// Plain text, which only a document can be.
    Text {
        media_type: String,
        data: String,
    },
    Url {
        url: String,
    },
    File {
        file_id: String,
    },
}

/// One SSE event from the Messages API stream endpoint. The API adds event types over time and
/// asks clients to ignore ones they do not know; those parse as `Unknown`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    MessageStart {
        message: MessageStart,
    },
    ContentBlockStart {
        index: u64,
        /// A [`ContentBlock`], as JSON so that fields it has no place for can be refused.
        content_block: Value,
    },
    ContentBlockDelta {
        index: u64,
        delta: ContentDelta,
    },
    ContentBlockStop {
        index: u64,
        /// Set when the block was cut off.
        #[serde(default)]
        incomplete: bool,
    },
    MessageDelta {
        delta: MessageDelta,
        #[serde(default)]
        usage: Option<Usage>,
    },
    MessageStop,
    Ping,
    Error {
        error: ErrorPayload,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MessageStart {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
    #[serde(default)]
    pub usage: Usage,
}

/// Token counts. Absent fields are unchanged since the previous report; `message_delta` usually
/// reports only `output_tokens`.
#[derive(Debug, Serialize, Deserialize, Default, Clone, Copy)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// `cache_creation_input_tokens` by how long the cache keeps them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone, Copy)]
pub struct CacheCreation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MessageDelta {
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
}

/// Body of a non-success HTTP response.
#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorPayload,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorPayload {
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<ErrorDetails>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorDetails {
    #[serde(default)]
    pub error_code: Option<String>,
}

/// `delta` payload of a `content_block_delta` event.
#[derive(Debug, Serialize, Deserialize)]
#[allow(clippy::enum_variant_names)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentDelta {
    TextDelta {
        text: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    /// Any other delta, such as `citations_delta`, or a malformed one of the types above.
    #[serde(untagged)]
    Other(Map<String, Value>),
}
