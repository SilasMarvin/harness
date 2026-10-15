//! Helpers for harness-core tests: a minimal policy, an event classifier, and tools with unusual
//! behavior. General-purpose helpers live in `harness-testing`.

// Helpers here are used across multiple `tests/*.rs` binaries; per-test
// compilations only see the subset they import. Silence the spurious
// "never used" warnings rather than scatter `#[allow(dead_code)]` on each item.
#![allow(dead_code)]

use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::ToolError;
use harness_core::ToolValue;
use serde_json::json;

/// The error result of a tool call a shutdown stopped, or a resume found unanswered.
pub const UNKNOWN_OUTCOME: &str =
    "unknown outcome: the process stopped while this call ran; it may or may not have taken effect";

/// Calls the model and dispatches tool calls, at most 16 at a time, until the model ends its turn.
pub struct ToolLoop;

#[async_trait]
impl Policy for ToolLoop {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ToolLoop".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        ToolLoopAt(NonZeroUsize::new(16).unwrap()).run(session).await
    }
}

/// Calls the model and dispatches tool calls, at most the given number at a time, until the model
/// ends its turn.
pub struct ToolLoopAt(pub NonZeroUsize);

#[async_trait]
impl Policy for ToolLoopAt {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "ToolLoopAt".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        loop {
            let request = session.build_request().await?;
            let outcome = session.step(request, self.0).await?;
            if outcome.stop == StopReason::EndTurn {
                return Ok(outcome.message);
            }
        }
    }
}

pub struct PanicTool;

#[async_trait::async_trait]
impl harness_core::DynTool for PanicTool {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "boom".into(),
            description: "Panic.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(
        &self,
        _input: serde_json::Value,
        _cx: harness_core::Cx,
    ) -> harness_core::Result<ToolValue, ToolError> {
        panic!("intentional panic for test");
    }
}

pub struct SlowTool {
    pub delay: std::time::Duration,
}

#[async_trait::async_trait]
impl harness_core::DynTool for SlowTool {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "slow".into(),
            description: "Sleep, then return.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(
        &self,
        _input: serde_json::Value,
        _cx: harness_core::Cx,
    ) -> harness_core::Result<ToolValue, ToolError> {
        tokio::time::sleep(self.delay).await;
        Ok(ToolValue::text("done"))
    }
}
