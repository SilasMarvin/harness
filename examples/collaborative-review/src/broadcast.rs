use async_trait::async_trait;
use harness_core::Address;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Text;
use harness_core::Tool;
use harness_tools::ToolError;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

pub struct BroadcastTool {
    peers: Vec<Address>,
}

impl BroadcastTool {
    pub fn new(peers: Vec<Address>) -> Self {
        Self { peers }
    }
}

#[derive(Debug, Deserialize)]
struct BroadcastArgs {
    content: String,
    /// Block until at least one peer replies.
    #[serde(default)]
    wait_for_response: bool,
}

#[async_trait]
impl Tool for BroadcastTool {
    fn name(&self) -> &str {
        "broadcast_message"
    }

    fn description(&self) -> &str {
        "Send a message to every peer. With wait_for_response, blocks until at least one peer replies."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Message to send.",
                },
                "wait_for_response": {
                    "type": "boolean",
                    "default": false,
                    "description": "Block until a peer replies.",
                },
            },
            "required": ["content"],
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> Result<Content, harness_core::Error> {
        let BroadcastArgs { content, wait_for_response } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        if content.trim().is_empty() {
            return Err(ToolError::InvalidArguments {
                message: "content must be non-empty".into(),
            }
            .into());
        }
        let sent_summary = self.broadcast(&cx, &content).await;
        if !wait_for_response {
            return Ok(vec![Box::new(Text { text: sent_summary }) as Box<dyn Block>]);
        }
        let wait_summary = wait(&cx).await?;
        Ok(vec![Box::new(Text { text: format!("{sent_summary}{wait_summary}") }) as Box<dyn Block>])
    }
}

impl BroadcastTool {
    async fn broadcast(&self, cx: &Cx, content: &str) -> String {
        let mut sent = 0usize;
        let mut closed = 0usize;
        for peer in &self.peers {
            let content = vec![Box::new(Text { text: content.to_string() }) as Box<dyn Block>];
            match cx.send(peer, content).await {
                Ok(()) => sent += 1,
                Err(_) => closed += 1,
            }
        }
        if closed == 0 {
            format!("broadcast to {sent} peer(s)")
        } else {
            format!(
                "broadcast to {sent} of {} peer(s); {closed} peer(s) already finished",
                self.peers.len()
            )
        }
    }
}

/// Block until a peer's message or an interrupt is queued. Non-consuming: the signal stays in the
/// inbox for the policy to handle on its next iteration.
async fn wait(cx: &Cx) -> Result<String, harness_core::Error> {
    match cx.wait_for_signal().await {
        Ok(()) => Ok("; a peer message or interrupt arrived".into()),
        Err(harness_core::Error::Closed) => Ok("; inbox closed, not waiting".into()),
        Err(e) => Err(e),
    }
}
