//! Request types of the Interactions API (see
//! <https://ai.google.dev/api/interactions-api>), kept crate-private.

use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

/// Request body of `POST /v1beta/interactions`.
#[derive(Debug, Serialize)]
pub struct Request {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<String>,
    pub input: Vec<Step>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    #[serde(skip_serializing_if = "GenerationConfig::is_empty")]
    pub generation_config: GenerationConfig,
    pub store: bool,
    pub stream: bool,
    /// Further top-level fields, from `ModelParams::extra`. None may be named in [`Self::FIELDS`].
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Request {
    /// Every field this type serializes other than `extra`.
    pub const FIELDS: &[&str] =
        &["model", "system_instruction", "input", "tools", "generation_config", "store", "stream"];
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<&'static str>,
    /// Further fields, from the `generation_config` of `ModelParams::extra`. None may be one that
    /// is set above.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl GenerationConfig {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Any,
    None,
    #[serde(untagged)]
    Allowed {
        allowed_tools: AllowedTools,
    },
}

#[derive(Debug, PartialEq, Serialize)]
pub struct AllowedTools {
    pub mode: &'static str,
    pub tools: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename = "function")]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// One entry of the conversation.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Step {
    UserInput {
        content: Vec<Content>,
    },
    SystemInput {
        content: Vec<Content>,
    },
    ModelOutput {
        content: Vec<Content>,
    },
    Thought {
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        summary: Vec<Content>,
    },
    FunctionCall {
        id: String,
        name: String,
        arguments: Value,
    },
    FunctionResult {
        call_id: String,
        name: String,
        result: FunctionResult,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum FunctionResult {
    Text(String),
    Parts(Vec<Content>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    Text { text: String },
    Image(Media),
    Document(Media),
}

impl Content {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// An image or a document, in one of `data` and `uri`.
#[derive(Debug, Default, Serialize)]
pub struct Media {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}
