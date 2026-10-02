//! `task`: delegate a prompt to a sub-agent and return its final reply.

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Text;
use harness_core::Tool;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::error::ToolError;

const DESCRIPTION: &str = r#"Delegate a task to a sub-agent and return the text of its final response. Pass a self-contained task description as `prompt`. The sub-agent's tools, model, and instructions were fixed when this tool was configured and may differ from yours."#;

#[derive(Debug, Deserialize)]
struct Args {
    prompt: String,
}

/// The `task` tool: each call spawns a copy of `agent` as a sub-agent of the caller, prompts it
/// with the call's `prompt`, and returns the text of its final message. A sub-agent that cannot be
/// spawned, fails, or replies without text fails the call. The sub-agent runs with whatever tools
/// `agent` holds, unconfined, with the host process's authority.
pub struct TaskTool {
    agent: Agent,
}

impl TaskTool {
    /// Delegate to sub-agents configured as `agent`.
    pub fn new(agent: Agent) -> Self {
        Self { agent }
    }
}

pub(crate) fn task_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": {
                "type": "string",
                "description": "What the sub-agent should do.",
            },
        },
        "required": ["prompt"],
    })
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        task_schema()
    }

    async fn call(&self, input: Value, cx: Cx) -> Result<Content, harness_core::Error> {
        let Args { prompt } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        if prompt.trim().is_empty() {
            return Err(
                ToolError::InvalidArguments { message: "prompt must be non-empty".into() }.into()
            );
        }
        let mut handle = cx
            .spawn(self.agent.clone())
            .prompt(prompt)
            .execute()
            .await
            .map_err(|e| sub_agent_error("could not be spawned", e))?;
        let message = handle.join().await.map_err(|e| sub_agent_error("failed", e))?;

        let mut out: Content = Vec::new();
        for block in &message.content {
            if let Some(t) = block.as_any().downcast_ref::<Text>() {
                out.push(Box::new(t.clone()) as Box<dyn Block>);
            }
        }
        if out.is_empty() {
            return Err(
                ToolError::Execution { message: "sub-agent returned no content".into() }.into()
            );
        }
        Ok(out)
    }
}

/// Cancellation and shutdown pass through unchanged; any other error is reported as the
/// sub-agent's.
fn sub_agent_error(what: &str, e: harness_core::Error) -> harness_core::Error {
    match e {
        harness_core::Error::Cancelled | harness_core::Error::ShutDown => e,
        e => ToolError::Execution { message: format!("sub-agent {what}: {e}") }.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use harness_core::AgentHandle;
    use harness_core::Cx;
    use harness_core::Harness;
    use harness_core::Middleware;
    use harness_core::ModelCall;
    use harness_core::ModelCallReq;
    use harness_core::Next;
    use harness_core::Outcome;
    use harness_core::Spawn;
    use harness_core::SpawnReq;
    use harness_core::text_of;
    use harness_policies::Chat;
    use harness_testing::ScriptedProvider;
    use harness_testing::Step;
    use serde_json::json;

    use super::*;

    #[test]
    fn task_tool_is_named_task() {
        let provider = ScriptedProvider::new([]);
        let agent = Agent::new(provider, Arc::new(Chat));
        assert_eq!(TaskTool::new(agent).name(), "task");
    }

    #[test]
    fn task_schema_requires_prompt() {
        let provider = ScriptedProvider::new([]);
        let agent = Agent::new(provider, Arc::new(Chat));
        let schema = TaskTool::new(agent).schema();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|v| v.as_str().expect("required string"))
            .collect();
        assert_eq!(required, vec!["prompt"]);
        assert_eq!(schema["properties"]["prompt"]["type"], "string");
    }

    /// Minimal middleware that records when it runs, used to verify
    /// per-agent middleware on the sub-agent's `Agent` is actually
    /// invoked when the sub-agent makes a model call.
    struct RecordingMw {
        hits: Arc<Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Middleware<ModelCall> for RecordingMw {
        async fn handle(
            &self,
            input: ModelCallReq,
            next: Next<ModelCall>,
        ) -> harness_core::Result<Outcome> {
            self.hits.lock().unwrap().push("recording");
            next.run(input).await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn per_agent_middleware_runs_only_for_that_agent() {
        // Middleware on the parent's harness — should run for parent's
        // own model calls AND for the sub-agent's model calls (sub-agent
        // inherits the parent's RuntimeShared middleware).
        let parent_hits: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        struct ParentMw(Arc<Mutex<Vec<&'static str>>>);
        #[async_trait]
        impl Middleware<ModelCall> for ParentMw {
            async fn handle(
                &self,
                input: ModelCallReq,
                next: Next<ModelCall>,
            ) -> harness_core::Result<Outcome> {
                self.0.lock().unwrap().push("parent");
                next.run(input).await
            }
        }

        // Middleware on the sub-agent's Agent (per-agent layer_model)
        // — should run ONLY for the sub-agent's model calls.
        let sub_hits: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let sub_mw = Arc::new(RecordingMw { hits: sub_hits.clone() });

        let sub_provider = ScriptedProvider::new(vec![Step::text("sub-agent reply")]);

        let sub = Agent::new(sub_provider, Arc::new(Chat))
            .params(Default::default())
            .layer_model(sub_mw.clone());

        let task = Arc::new(TaskTool::new(sub));

        // The parent provider yields a `task` tool call on the first
        // model call, then a plain text reply on the second.
        let parent_provider = ScriptedProvider::new(vec![
            Step::tool_call("test-call-id", "task", json!({ "prompt": "do the thing" })),
            Step::text("parent done"),
        ]);

        let parent =
            Agent::new(parent_provider, Arc::new(Chat)).params(Default::default()).tool(task);

        let harness =
            Harness::builder().layer_model(Arc::new(ParentMw(parent_hits.clone()))).build();

        let _ = harness.spawn(parent).prompt("go").execute().await.unwrap().join().await.unwrap();

        // Parent harness middleware ran for parent's own model calls
        // AND for the sub-agent's model call (sub-agent inherits the
        // parent's RuntimeShared, including its middleware).
        let p = parent_hits.lock().unwrap().clone();
        assert!(
            p.len() >= 2,
            "parent harness middleware should run for parent + sub calls; got: {p:?}",
        );

        // Per-agent sub middleware ran ONLY for the sub-agent's
        // single model call.
        let s = sub_hits.lock().unwrap().clone();
        assert_eq!(s, vec!["recording"], "sub-agent middleware hits: {s:?}");

        harness.shutdown().await;
    }

    /// Records when its `handle` runs so we can assert per-agent
    /// `Middleware<Spawn>` was actually invoked.
    struct RecordingSpawnMw {
        hits: Arc<Mutex<u32>>,
    }

    #[async_trait]
    impl Middleware<Spawn> for RecordingSpawnMw {
        async fn handle(
            &self,
            input: SpawnReq,
            next: Next<Spawn>,
        ) -> harness_core::Result<AgentHandle> {
            *self.hits.lock().unwrap() += 1;
            next.run(input).await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn per_agent_spawn_middleware_runs_when_spawning_sub_agent() {
        let sub_hits: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let sub_mw = Arc::new(RecordingSpawnMw { hits: sub_hits.clone() });

        let sub_provider = ScriptedProvider::new(vec![Step::text("sub-agent reply")]);

        let sub = Agent::new(sub_provider, Arc::new(Chat)).layer_spawn(sub_mw.clone());

        let task = Arc::new(TaskTool::new(sub));

        let parent_provider = ScriptedProvider::new(vec![
            Step::tool_call("test-call-id", "task", json!({ "prompt": "do it" })),
            Step::text("parent done"),
        ]);

        let parent =
            Agent::new(parent_provider, Arc::new(Chat)).params(Default::default()).tool(task);

        let harness = Harness::builder().build();
        let _ = harness.spawn(parent).prompt("go").execute().await.unwrap().join().await.unwrap();

        assert_eq!(
            *sub_hits.lock().unwrap(),
            1,
            "per-agent spawn middleware must run exactly once when the sub-agent is spawned",
        );

        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn per_agent_budget_rejects_root_spawn_at_depth_zero() {
        // Per-agent `Budget` depth/live-agents enforcement fires for any
        // Agent that layers it on, including a root spawn.
        let budget = Arc::new(harness_middleware::Budget::new().max_depth(0));
        let provider = ScriptedProvider::new([]);
        let agent = Agent::new(provider, Arc::new(Chat)).layer_spawn(budget);

        let harness = Harness::builder().build();
        let result = harness.spawn(agent).prompt("go").execute().await;

        let err = match result {
            Ok(_) => panic!("per-agent budget with max_depth=0 must reject the root spawn"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("budget") || err.contains("depth"),
            "expected budget-exceeded error, got: {err}",
        );

        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_returns_sub_agent_text() {
        let provider = ScriptedProvider::new(vec![Step::text("sub-agent reply")]);
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = TaskTool::new(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let out = tool.call(json!({ "prompt": "do the thing" }), cx).await.expect("task call");
        assert_eq!(text_of(&out), "sub-agent reply");
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_propagates_provider_error() {
        let provider = ScriptedProvider::new(vec![Step::error("upstream 503")]);
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = TaskTool::new(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let err =
            tool.call(json!({ "prompt": "x" }), cx).await.expect_err("provider error must surface");
        let msg = err.to_string();
        assert!(msg.contains("sub-agent failed"), "the failure must name the sub-agent: {msg}");
        assert!(msg.contains("upstream 503"), "expected provider error message, got: {msg}");
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_fails_when_the_sub_agent_cannot_be_spawned() {
        let agent = Agent::new(ScriptedProvider::new([]), Arc::new(Chat));
        let tool = TaskTool::new(agent);

        let budget = Arc::new(harness_middleware::Budget::new().max_depth(0));
        let harness = Harness::builder().layer_spawn(budget).build();
        let cx = Cx::for_test(&harness);
        let err = tool.call(json!({ "prompt": "x" }), cx).await.expect_err("spawn must fail");
        let msg = err.to_string();
        assert!(msg.contains("sub-agent could not be spawned"), "got: {msg}");
        assert!(msg.contains("depth"), "the cause must be kept: {msg}");
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_rejects_missing_prompt() {
        let provider = ScriptedProvider::new([]);
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = TaskTool::new(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let err = tool.call(json!({}), cx).await.expect_err("missing prompt must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("missing field") || msg.contains("prompt"),
            "expected serde-style error mentioning prompt, got: {msg}",
        );
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_rejects_empty_prompt() {
        let provider = ScriptedProvider::new([]);
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = TaskTool::new(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let err = tool
            .call(json!({ "prompt": "   " }), cx)
            .await
            .expect_err("whitespace-only prompt must be rejected");
        assert!(err.to_string().contains("non-empty"));
        harness.shutdown().await;
    }
}
