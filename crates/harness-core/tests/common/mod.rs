//! Helpers for harness-core tests: a minimal policy, an event classifier, and tools with unusual
//! behavior. General-purpose helpers live in `harness-testing`.

// Helpers here are used across multiple `tests/*.rs` binaries; per-test
// compilations only see the subset they import. Silence the spurious
// "never used" warnings rather than scatter `#[allow(dead_code)]` on each item.
#![allow(dead_code)]

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::AgentFinished;
use harness_core::AgentSpawned;
use harness_core::Content;
use harness_core::Custom;
use harness_core::Event;
use harness_core::Message;
use harness_core::MessageAppended;
use harness_core::ObserverLagged;
use harness_core::Policy;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::Text;
use harness_core::TextDelta;
use harness_core::ToolCallCompleted;
use harness_core::ToolCallRequested;
use harness_core::TurnCompleted;
use harness_core::TurnStarted;
use harness_core::Unknown;
use serde_json::json;

/// Calls the model and dispatches tool calls until the model ends its turn.
pub struct ToolLoop;

#[async_trait]
impl Policy for ToolLoop {
    async fn run(&self, mut session: Session) -> harness_core::Result<Arc<Message>> {
        loop {
            let outcome = session.step(session.build_request()).await?;
            if outcome.stop == StopReason::EndTurn {
                return Ok(outcome.message);
            }
        }
    }
}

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
    } else if ev.as_any().downcast_ref::<ObserverLagged>().is_some() {
        "observer_lagged"
    } else if ev.as_any().downcast_ref::<Custom>().is_some() {
        "custom"
    } else if ev.as_any().downcast_ref::<Unknown>().is_some() {
        "unknown"
    } else {
        "other"
    }
}

pub struct PanicTool;

#[async_trait::async_trait]
impl harness_core::Tool for PanicTool {
    fn name(&self) -> &str {
        "boom"
    }
    fn description(&self) -> &str {
        "Panic."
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
    fn description(&self) -> &str {
        "Sleep, then return."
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
