use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::text_content;
use schemars::JsonSchema;
use serde::Deserialize;

pub struct BroadcastTool {
    peers: Vec<AgentId>,
}

impl BroadcastTool {
    pub fn new(peers: Vec<AgentId>) -> Self {
        Self { peers }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BroadcastInput {
    /// Message to send.
    content: String,
    /// Whether to block until a peer replies.
    wait_for_response: bool,
}

impl Tool for BroadcastTool {
    type Input = BroadcastInput;
    type Output = String;

    fn name(&self) -> &str {
        "broadcast_message"
    }

    fn description(&self) -> &str {
        "Send a message to every peer. With wait_for_response, blocks until at least one peer replies."
    }

    async fn call(&self, input: BroadcastInput, cx: Cx) -> harness_core::Result<String, ToolError> {
        let BroadcastInput { content, wait_for_response } = input;
        if content.trim().is_empty() {
            return Err(ToolError::message("content must be non-empty"));
        }
        let sent_summary = self.broadcast(&cx, &content);
        if !wait_for_response {
            return Ok(sent_summary);
        }
        let wait_summary = wait(&cx).await?;
        Ok(format!("{sent_summary}{wait_summary}"))
    }
}

impl BroadcastTool {
    fn broadcast(&self, cx: &Cx, content: &str) -> String {
        let mut sent = 0usize;
        let mut closed = 0usize;
        for &peer in &self.peers {
            match cx.send(peer, text_content(content)) {
                Ok(()) => sent += 1,
                Err(_) => closed += 1,
            }
        }
        if closed == 0 {
            format!("broadcast to {sent} peer(s)")
        } else {
            format!(
                "broadcast to {sent} of {} peer(s); {closed} peer(s) no longer accept messages",
                self.peers.len()
            )
        }
    }
}

/// Block until a peer's message is queued, leaving it for the policy to receive.
async fn wait(cx: &Cx) -> Result<String, harness_core::Error> {
    match cx.wait_for_delivery().await {
        Ok(()) => Ok("; a peer message arrived".into()),
        Err(harness_core::Error::Closed) => Ok("; inbox closed, not waiting".into()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harness_core::DynTool;
    use harness_core::Harness;
    use harness_core::NoopJournal;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn the_model_must_say_whether_to_wait() {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let tool = BroadcastTool::new(Vec::new());
        let err = tool
            .invoke(json!({ "content": "hi" }), Cx::for_test(&harness))
            .await
            .expect_err("wait_for_response is required");
        assert!(err.to_string().contains("wait_for_response"), "got: {err}");
        harness.shutdown().await;
    }
}
