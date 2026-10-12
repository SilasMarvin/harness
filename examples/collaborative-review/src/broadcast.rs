use async_trait::async_trait;
use harness_core::Address;
use harness_core::Block;
use harness_core::Cx;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolError;
use harness_tools::Error as ToolsError;
use schemars::JsonSchema;
use serde::Deserialize;

pub struct BroadcastTool {
    peers: Vec<Address>,
}

impl BroadcastTool {
    pub fn new(peers: Vec<Address>) -> Self {
        Self { peers }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BroadcastArgs {
    /// Message to send.
    content: String,
    /// Block until a peer replies.
    #[serde(default)]
    wait_for_response: bool,
}

#[async_trait]
impl Tool for BroadcastTool {
    type Input = BroadcastArgs;
    type Output = String;

    fn name(&self) -> &str {
        "broadcast_message"
    }

    fn description(&self) -> &str {
        "Send a message to every peer. With wait_for_response, blocks until at least one peer replies."
    }

    async fn call(&self, input: BroadcastArgs, cx: Cx) -> harness_core::Result<String, ToolError> {
        let BroadcastArgs { content, wait_for_response } = input;
        if content.trim().is_empty() {
            return Err(ToolsError::InvalidArguments {
                message: "content must be non-empty".into(),
            }
            .into());
        }
        let sent_summary = self.broadcast(&cx, &content).await;
        if !wait_for_response {
            return Ok(sent_summary);
        }
        let wait_summary = wait(&cx).await?;
        Ok(format!("{sent_summary}{wait_summary}"))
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
