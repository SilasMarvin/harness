use std::sync::Arc;

use futures::stream::BoxStream;
use serde::Deserialize;
use serde::Serialize;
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delta {
    Text(String),
    /// Reasoning content streamed by providers that expose thinking inline
    /// (e.g. OpenAI's Responses API reasoning items, or models that emit
    /// `<think>...</think>` markers in their text stream). Adapters split
    /// inline thinking tags into `Reasoning` deltas here so the reasoning
    /// text never reaches `TextDelta`-driven surfaces as ordinary prose.
    Reasoning(String),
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
    pub reasoning_effort: Option<ReasoningEffort>,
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
            reasoning_effort: None,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_effort_serializes_lowercase() {
        let cases = [
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
        ];
        for (effort, expected) in cases {
            let v = serde_json::to_value(effort).unwrap();
            assert_eq!(v, serde_json::Value::String(expected.to_string()));
            let back: ReasoningEffort = serde_json::from_value(v).unwrap();
            assert_eq!(back, effort);
        }
    }

    #[test]
    fn model_params_default_has_no_reasoning_effort() {
        let p = ModelParams::default();
        assert_eq!(p.reasoning_effort, None);
    }
}
