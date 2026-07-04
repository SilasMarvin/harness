use std::sync::Arc;

use futures::stream::BoxStream;
use serde_json::Map;
use serde_json::Value;

use crate::content::Message;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
}

impl StopReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            StopReason::EndTurn => "end_turn",
            StopReason::ToolUse => "tool_use",
        }
    }
}

/// Live streaming deltas → drive `TextDelta` events / UI only. Never stored.
#[derive(Debug)]
pub enum Delta {
    Text(String),
    /// Provider announced a new tool_use block. Adapters concatenate the
    /// partial-args buffer (via subsequent `ToolUseArgs`) into the final
    /// `ToolUse` block at `Done` time; core does not parse partial JSON.
    ToolUseStart {
        id: String,
        name: String,
    },
    /// Partial JSON for the tool_use currently identified by `id`.
    ToolUseArgs {
        id: String,
        json: String,
    },
}

#[derive(Debug)]
pub enum ProviderEvent {
    Delta(Delta),
    Done { content: crate::content::Content, stop: StopReason, usage: Usage },
    Error(String),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Debug)]
pub enum ToolChoice {
    Auto,
    Required,
    None,
    Named(String),
}

#[derive(Clone, Debug)]
pub struct ModelParams {
    pub model: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub stop: Vec<String>,
    pub tool_choice: Option<ToolChoice>,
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

#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub schema: Value,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub messages: Vec<Arc<Message>>,
    pub tools: Vec<ToolSpec>,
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

pub trait Provider: Send + Sync {
    fn complete(&self, request: Request) -> BoxStream<'static, ProviderEvent>;

    /// Optional model-specific token count for compaction middleware. Default: unknown.
    fn count_tokens(&self, _messages: &[Arc<Message>]) -> Option<usize> {
        None
    }
}
