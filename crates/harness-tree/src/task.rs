//! `remote_task`: delegate a prompt to an agent in another runtime and return its final reply.

use async_trait::async_trait;
use harness_core::AgentId;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Result;
use harness_core::Text;
use harness_core::Tool;
use serde_json::Value;
use serde_json::json;

use crate::node::TreeNode;

const DESCRIPTION: &str = "Delegate a task to an agent in another runtime and return the text of its final response. Pass a self-contained task description as `prompt`. The remote agent's tools, model, and instructions are chosen by the runtime that runs it.";

/// The `remote_task` tool: each call links a child of the caller through `tree`, asks the tree
/// service `child_service` to spawn it with the payload `{"prompt": <prompt>}`, waits for it, and
/// returns the text of its final message. The child is a real child of the caller: cancelling the
/// caller cancels it. A child that cannot be spawned, fails, or replies without text fails the
/// call.
///
/// The remote agent is whatever `child_service`'s factory builds from the payload (see
/// [`RemoteTask::prompt_of`]), and runs unconfined, with the authority of that runtime's process.
pub struct RemoteTask {
    tree: TreeNode,
    child_service: AgentId,
}

impl RemoteTask {
    /// Delegate to children spawned by the tree service `child_service`.
    pub fn new(tree: TreeNode, child_service: AgentId) -> Self {
        Self { tree, child_service }
    }

    /// The prompt in a payload sent by this tool, for the child service's factory.
    pub fn prompt_of(payload: &Value) -> Result<String> {
        payload
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::InvalidSpawn("remote_task payload has no string `prompt`".into()))
    }
}

#[async_trait]
impl Tool for RemoteTask {
    fn name(&self) -> &str {
        "remote_task"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "What the remote agent should do."},
            },
            "required": ["prompt"],
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> Result<Content> {
        let prompt = Self::prompt_of(&input)
            .map_err(|_| Error::Tool("invalid arguments: `prompt` must be a string".into()))?;
        if prompt.trim().is_empty() {
            return Err(Error::Tool("invalid arguments: prompt must be non-empty".into()));
        }
        let payload = json!({ "prompt": prompt });
        let child = self
            .tree
            .spawn_remote(&cx, self.child_service, payload)
            .await
            .map_err(|e| remote_error("could not be spawned", e))?;
        let cancelled = cx.cancel_token();
        let outcome = tokio::select! {
            biased;
            _ = cancelled.cancelled() => return Err(Error::Cancelled),
            outcome = child.wait() => outcome.map_err(|e| remote_error("was lost", e))?,
        };
        if let Some(error) = outcome.error {
            return Err(Error::Tool(format!("remote agent failed: {error}")));
        }
        let text = outcome.message.map(|m| m.text()).unwrap_or_default();
        if text.is_empty() {
            return Err(Error::Tool("remote agent returned no text".into()));
        }
        Ok(vec![Box::new(Text { text })])
    }
}

/// Cancellation passes through unchanged; any other error is reported as the remote agent's.
fn remote_error(what: &str, e: Error) -> Error {
    match e {
        Error::Cancelled => e,
        e => Error::Tool(format!("remote agent {what}: {e}")),
    }
}
