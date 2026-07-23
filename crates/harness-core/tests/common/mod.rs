//! Mock provider for harness-core tests. Replays a scripted stream of `ProviderEvent`s.

// Helpers here are used across multiple `tests/*.rs` binaries; per-test
// compilations only see the subset they import. Silence the spurious
// "never used" warnings rather than scatter `#[allow(dead_code)]` on each item.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_core::content::Content;
use harness_core::content::Reasoning;
use harness_core::content::Text;
use harness_core::content::ToolUse;
use harness_core::event::AgentFinished;
use harness_core::event::AgentSpawned;
use harness_core::event::Custom;
use harness_core::event::Event;
use harness_core::event::MessageAppended;
use harness_core::event::TextDelta;
use harness_core::event::ToolCallCompleted;
use harness_core::event::ToolCallRequested;
use harness_core::event::TurnCompleted;
use harness_core::event::TurnStarted;
use harness_core::event::Unknown;
use harness_core::provider::Delta;
use harness_core::provider::Provider;
use harness_core::provider::ProviderEvent;
use harness_core::provider::Request;
use harness_core::provider::StopReason;
use serde_json::json;

/// Stable string tag for an event, matching the typetag `name` on each
/// variant. `"other"` is returned for any unrecognized variant.
pub fn event_kind(ev: &dyn Event) -> &'static str {
    if ev.as_any().downcast_ref::<AgentSpawned>().is_some() {
        "agent_spawned"
    } else if ev.as_any().downcast_ref::<TurnStarted>().is_some() {
        "turn_started"
    } else if ev.as_any().downcast_ref::<TextDelta>().is_some() {
        "text_delta"
    } else if ev.as_any().downcast_ref::<MessageAppended>().is_some() {
        "message_appended"
    } else if ev.as_any().downcast_ref::<ToolCallRequested>().is_some() {
        "tool_call_requested"
    } else if ev.as_any().downcast_ref::<ToolCallCompleted>().is_some() {
        "tool_call_completed"
    } else if ev.as_any().downcast_ref::<TurnCompleted>().is_some() {
        "turn_completed"
    } else if ev.as_any().downcast_ref::<AgentFinished>().is_some() {
        "agent_finished"
    } else if ev.as_any().downcast_ref::<Custom>().is_some() {
        "custom"
    } else if ev.as_any().downcast_ref::<Unknown>().is_some() {
        "unknown"
    } else {
        "other"
    }
}

/// Drain the harness broadcast bus until `expected_finished` `AgentFinished`
/// events are observed, or `timeout` elapses. Panics on timeout.
///
/// `RecvError::Lagged` is treated as "continue draining" — events between
/// the old and new receiver positions are skipped. Tests that assert on
/// specific kinds should tolerate gaps in that case.
pub async fn drain_bus(
    mut rx: tokio::sync::broadcast::Receiver<Arc<dyn Event>>,
    expected_finished: usize,
    timeout: Duration,
) -> Vec<Arc<dyn Event>> {
    assert!(expected_finished > 0, "expected_finished must be > 0");
    match tokio::time::timeout(timeout, async {
        let mut out = Vec::new();
        let mut seen = 0usize;
        while seen < expected_finished {
            match rx.recv().await {
                Ok(ev) => {
                    if ev.as_any().downcast_ref::<AgentFinished>().is_some() {
                        seen += 1;
                    }
                    out.push(ev);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        out
    })
    .await
    {
        Ok(events) => events,
        Err(_) => panic!(
            "drain_bus: timed out after {timeout:?} waiting for {expected_finished} AgentFinished"
        ),
    }
}

#[derive(Clone, Debug)]
pub struct ScriptStep {
    pub deltas: Vec<String>,
    pub final_text: Option<String>,
    pub reasoning_text: Option<String>,
    /// Reasoning deltas yielded as `Delta::Reasoning(s)` per chunk.
    /// The `Done.content` is built without a `Block::Reasoning`
    /// (`reasoning_text` is `None`) so the consumer's accumulator is
    /// exercised. Set alongside `deltas` or in place of `final_text`.
    pub reasoning_deltas: Vec<String>,
    pub tool_uses: Vec<(String, String, serde_json::Value)>,
    pub stop: StopReason,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl ScriptStep {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            deltas: vec![],
            final_text: Some(text.into()),
            reasoning_text: None,
            reasoning_deltas: Vec::new(),
            tool_uses: Vec::new(),
            stop: StopReason::EndTurn,
            input_tokens: 10,
            output_tokens: 5,
        }
    }

    pub fn deltas(text: impl Into<String>) -> Self {
        let t: String = text.into();
        let chars: Vec<String> = t.chars().map(|c| c.to_string()).collect();
        Self {
            deltas: chars,
            final_text: Some(t),
            reasoning_text: None,
            reasoning_deltas: Vec::new(),
            tool_uses: Vec::new(),
            stop: StopReason::EndTurn,
            input_tokens: 10,
            output_tokens: 5,
        }
    }

    pub fn reasoning(text: impl Into<String>) -> Self {
        Self {
            deltas: vec![],
            final_text: None,
            reasoning_text: Some(text.into()),
            reasoning_deltas: Vec::new(),
            tool_uses: Vec::new(),
            stop: StopReason::EndTurn,
            input_tokens: 10,
            output_tokens: 5,
        }
    }

    /// Emit `Delta::Reasoning` for each character of `text` with an
    /// empty `Done.content` (no `Block::Reasoning` pre-seeded) so the
    /// `run_provider_stream` consumer accumulates the reasoning buffer
    /// and injects the `Block::Reasoning` itself. Drives both the live
    /// `ReasoningDelta` event and the final `Block::Reasoning` path.
    pub fn reasoning_deltas(text: impl Into<String>) -> Self {
        let t: String = text.into();
        let chars: Vec<String> = t.chars().map(|c| c.to_string()).collect();
        Self {
            deltas: vec![],
            final_text: None,
            reasoning_text: None,
            reasoning_deltas: chars,
            tool_uses: Vec::new(),
            stop: StopReason::EndTurn,
            input_tokens: 10,
            output_tokens: 5,
        }
    }

    pub fn tool_call(id: &str, name: &str, input: serde_json::Value) -> Self {
        Self {
            deltas: vec![],
            final_text: None,
            reasoning_text: None,
            reasoning_deltas: Vec::new(),
            tool_uses: vec![(id.to_string(), name.to_string(), input)],
            stop: StopReason::ToolUse,
            input_tokens: 12,
            output_tokens: 7,
        }
    }

    pub fn tool_calls<I>(calls: I) -> Self
    where
        I: IntoIterator<Item = (String, String, serde_json::Value)>,
    {
        Self {
            deltas: vec![],
            final_text: None,
            reasoning_text: None,
            reasoning_deltas: Vec::new(),
            tool_uses: calls.into_iter().collect(),
            stop: StopReason::ToolUse,
            input_tokens: 12,
            output_tokens: 7,
        }
    }
}

pub struct ScriptedProvider {
    script: std::sync::Mutex<VecDeque<ScriptStep>>,
}

impl ScriptedProvider {
    pub fn new(script: Vec<ScriptStep>) -> Arc<Self> {
        Arc::new(Self { script: std::sync::Mutex::new(script.into()) })
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn complete(&self, _request: Request) -> BoxStream<'static, ProviderEvent> {
        let step = self.script.lock().unwrap().pop_front();
        let stream = async_stream::stream! {
            let Some(step) = step else {
                yield ProviderEvent::Error("script exhausted".into());
                return;
            };
            for d in step.deltas {
                yield ProviderEvent::Delta(Delta::Text(d));
            }
            // Delta::Reasoning stream — exercises the consumer's
            // accumulator and the live ReasoningDelta event.
            for chunk in step.reasoning_deltas {
                yield ProviderEvent::Delta(Delta::Reasoning(chunk));
            }
            let mut content: Content = Vec::new();
            if let Some(text) = step.final_text {
                if !text.is_empty() {
                    content.push(Box::new(Text { text }));
                }
            }
            if let Some(reasoning) = step.reasoning_text {
                if !reasoning.is_empty() {
                    content.push(Box::new(Reasoning { text: reasoning }));
                }
            }
            for (id, name, input) in step.tool_uses {
                content.push(Box::new(ToolUse { id, name, input }));
            }
            yield ProviderEvent::Done {
                content,
                stop: step.stop,
                usage: harness_core::provider::Usage {
                    input_tokens: step.input_tokens,
                    output_tokens: step.output_tokens,
                },
            };
        };
        Box::pin(stream)
    }
}

pub fn echo_tool_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {"text": {"type": "string"}},
        "required": ["text"]
    })
}

pub struct EchoTool;

#[async_trait::async_trait]
impl harness_core::Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn schema(&self) -> serde_json::Value {
        echo_tool_schema()
    }
    async fn call(
        &self,
        input: serde_json::Value,
        _cx: harness_core::Cx,
    ) -> harness_core::Result<Content> {
        let text = input.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
        Ok(vec![Box::new(Text { text: format!("echoed: {text}") })])
    }
}

pub struct PanicTool;

#[async_trait::async_trait]
impl harness_core::Tool for PanicTool {
    fn name(&self) -> &str {
        "boom"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    async fn call(
        &self,
        _input: serde_json::Value,
        _cx: harness_core::Cx,
    ) -> harness_core::Result<Content> {
        panic!("intentional panic for test");
    }
}

pub struct SlowTool {
    pub delay: std::time::Duration,
}

#[async_trait::async_trait]
impl harness_core::Tool for SlowTool {
    fn name(&self) -> &str {
        "slow"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type": "object"})
    }
    async fn call(
        &self,
        _input: serde_json::Value,
        _cx: harness_core::Cx,
    ) -> harness_core::Result<Content> {
        tokio::time::sleep(self.delay).await;
        Ok(vec![Box::new(Text { text: "done".into() })])
    }
}
