//! `task` — delegate a task to a sub-agent built from the [`Agent`]
//! passed at construction time. Returns the sub-agent's final
//! response as the tool's output.

use std::sync::Arc;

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

const DESCRIPTION: &str = r#"Delegate a task to a sub-agent. The sub-agent is configured at task-tool-construction time (which tools, provider, policy, model params, and per-agent middleware it has). Pass a task description; the sub-agent's final response is returned. The sub-agent does NOT have access to `task` itself, so it cannot recurse."#;

#[derive(Debug, Deserialize)]
struct Args {
    prompt: String,
}

/// Wrap any [`Agent`] as a `task` tool. Returns the sub-agent's final
/// response as the tool's output.
pub fn task_tool(agent: Agent) -> Arc<dyn Tool> {
    Arc::new(TaskTool { agent })
}

struct TaskTool {
    agent: Agent,
}

pub(crate) fn task_schema() -> Value {
    json!({
        "description": DESCRIPTION,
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
        let handle =
            cx.spawn(self.agent.clone(), harness_core::Seed::Prompt(prompt)).execute().await?;
        let message = handle.join().await?;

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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use harness_core::Chat;
    use harness_core::Cx;
    use harness_core::Harness;
    use harness_core::InLoopMiddleware;
    use harness_core::ModelCall;
    use harness_core::Next;
    use harness_core::Operation;
    use harness_core::Outcome;
    use harness_core::Request;
    use harness_core::Spawn;
    use harness_core::SpawnReq;
    use harness_core::StopReason;
    use harness_core::Text;
    use harness_core::ToolUse;
    use harness_core::content::Content;
    use harness_core::mailbox::Inbox;
    use harness_core::provider::Delta;
    use harness_core::provider::Provider;
    use harness_core::provider::ProviderEvent;
    use harness_core::provider::Usage;
    use serde_json::Value;
    use serde_json::json;

    use super::*;

    /// Minimal scripted provider: replays a fixed sequence of responses,
    /// one per `complete` call. Each response either yields a
    /// `text` chunk + EndTurn or an `error` string.
    struct ScriptedProvider {
        steps: Mutex<VecDeque<Step>>,
    }

    enum Step {
        Text(String),
        Error(String),
        ToolCall { name: String, input: Value },
    }

    impl ScriptedProvider {
        fn new(steps: Vec<Step>) -> Arc<Self> {
            Arc::new(Self { steps: Mutex::new(steps.into()) })
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn complete(&self, _request: Request) -> BoxStream<'static, ProviderEvent> {
            let step = self.steps.lock().unwrap().pop_front();
            let stream = async_stream::stream! {
                let Some(step) = step else {
                    yield ProviderEvent::Error("script exhausted".into());
                    return;
                };
                match step {
                    Step::Text(s) => {
                        if !s.is_empty() {
                            yield ProviderEvent::Delta(Delta::Text(s.clone()));
                        }
                        let mut content: Content = Vec::new();
                        if !s.is_empty() {
                            content.push(Box::new(Text { text: s }));
                        }
                        yield ProviderEvent::Done {
                            content,
                            stop: StopReason::EndTurn,
                            usage: Usage::default(),
                        };
                    }
                    Step::Error(e) => yield ProviderEvent::Error(e),
                    Step::ToolCall { name, input } => {
                        let content: Content = vec![Box::new(ToolUse {
                            id: "test-call-id".into(),
                            name,
                            input,
                        })];
                        yield ProviderEvent::Done {
                            content,
                            stop: StopReason::ToolUse,
                            usage: Usage::default(),
                        };
                    }
                }
            };
            Box::pin(stream)
        }
    }

    fn text_of(out: Content) -> String {
        let mut s = String::new();
        for b in out {
            if let Some(t) = b.as_any().downcast_ref::<Text>() {
                s.push_str(&t.text);
            }
        }
        s
    }

    #[test]
    fn task_tool_name_is_task() {
        let provider = ScriptedProvider::new(Vec::new());
        let agent = Agent::new(provider, Arc::new(Chat));
        assert_eq!(task_tool(agent).name(), "task");
    }

    #[test]
    fn task_schema_requires_prompt() {
        let provider = ScriptedProvider::new(Vec::new());
        let agent = Agent::new(provider, Arc::new(Chat));
        let schema = task_tool(agent).schema();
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
    impl InLoopMiddleware<ModelCall> for RecordingMw {
        async fn handle(
            &self,
            input: <ModelCall as Operation>::In,
            cx: Cx,
            next: Next<ModelCall>,
        ) -> harness_core::Result<<ModelCall as Operation>::Out> {
            self.hits.lock().unwrap().push("recording");
            next.run(input, cx).await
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
        impl InLoopMiddleware<ModelCall> for ParentMw {
            async fn handle(
                &self,
                input: Request,
                cx: Cx,
                next: Next<ModelCall>,
            ) -> harness_core::Result<Outcome> {
                self.0.lock().unwrap().push("parent");
                next.run(input, cx).await
            }
        }

        // Middleware on the sub-agent's Agent (per-agent layer_model)
        // — should run ONLY for the sub-agent's model calls.
        let sub_hits: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let sub_mw = Arc::new(RecordingMw { hits: sub_hits.clone() });

        let sub_provider = ScriptedProvider::new(vec![Step::Text("sub-agent reply".into())]);

        let sub = Agent::new(sub_provider, Arc::new(Chat))
            .params(Default::default())
            .layer_model(sub_mw.clone());

        let task = task_tool(sub);

        // The parent provider yields a `task` tool call on the first
        // model call, then a plain text reply on the second.
        let parent_provider = ScriptedProvider::new(vec![
            Step::ToolCall { name: "task".into(), input: json!({ "prompt": "do the thing" }) },
            Step::Text("parent done".into()),
        ]);

        let parent =
            Agent::new(parent_provider, Arc::new(Chat)).params(Default::default()).tool(task);

        let harness =
            Harness::builder().layer_model(Arc::new(ParentMw(parent_hits.clone()))).build();

        let _ = harness
            .spawn(parent, harness_core::Seed::Prompt("go".into()))
            .execute()
            .await
            .unwrap()
            .join()
            .await
            .unwrap();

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
    /// `BoundaryMiddleware<Spawn>` was actually invoked.
    struct RecordingSpawnMw {
        hits: Arc<Mutex<u32>>,
    }

    #[async_trait]
    impl harness_core::BoundaryMiddleware<Spawn> for RecordingSpawnMw {
        async fn handle(
            &self,
            input: SpawnReq,
            next: harness_core::BoundaryNext<Spawn>,
        ) -> harness_core::Result<harness_core::AgentHandle> {
            *self.hits.lock().unwrap() += 1;
            next.run(input).await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn per_agent_spawn_middleware_runs_when_spawning_sub_agent() {
        let sub_hits: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let sub_mw = Arc::new(RecordingSpawnMw { hits: sub_hits.clone() });

        let sub_provider = ScriptedProvider::new(vec![Step::Text("sub-agent reply".into())]);

        let sub = Agent::new(sub_provider, Arc::new(Chat)).layer_spawn(sub_mw.clone());

        let task = task_tool(sub);

        let parent_provider = ScriptedProvider::new(vec![
            Step::ToolCall { name: "task".into(), input: json!({ "prompt": "do it" }) },
            Step::Text("parent done".into()),
        ]);

        let parent =
            Agent::new(parent_provider, Arc::new(Chat)).params(Default::default()).tool(task);

        let harness = Harness::builder().build();
        let _ = harness
            .spawn(parent, harness_core::Seed::Prompt("go".into()))
            .execute()
            .await
            .unwrap()
            .join()
            .await
            .unwrap();

        assert_eq!(
            *sub_hits.lock().unwrap(),
            1,
            "per-agent spawn middleware must run exactly once when the sub-agent is spawned",
        );

        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn per_agent_budget_rejects_root_spawn_at_depth_zero() {
        // Regression test: per-agent `Budget` depth/live-agents enforcement
        // fires for any Agent that layers it on.
        let budget = Arc::new(middleware::budget::Budget::new(harness_core::config::Limits {
            max_depth: 0,
            ..Default::default()
        }));
        let provider = ScriptedProvider::new(Vec::new());
        let agent = Agent::new(provider, Arc::new(Chat)).layer_spawn(budget);

        let harness = Harness::builder().build();
        let result = harness.spawn(agent, harness_core::Seed::Prompt("go".into())).execute().await;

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
        let provider = ScriptedProvider::new(vec![Step::Text("sub-agent reply".into())]);
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = task_tool(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness, Inbox::new());
        let out = tool.call(json!({ "prompt": "do the thing" }), cx).await.expect("task call");
        assert_eq!(text_of(out), "sub-agent reply");
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_propagates_provider_error() {
        let provider = ScriptedProvider::new(vec![Step::Error("upstream 503".into())]);
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = task_tool(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness, Inbox::new());
        let err =
            tool.call(json!({ "prompt": "x" }), cx).await.expect_err("provider error must surface");
        let msg = err.to_string();
        assert!(msg.contains("upstream 503"), "expected provider error message, got: {msg}",);
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_rejects_missing_prompt() {
        let provider = ScriptedProvider::new(Vec::new());
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = task_tool(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness, Inbox::new());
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
        let provider = ScriptedProvider::new(Vec::new());
        let agent = Agent::new(provider, Arc::new(Chat));
        let tool = task_tool(agent);

        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness, Inbox::new());
        let err = tool
            .call(json!({ "prompt": "   " }), cx)
            .await
            .expect_err("whitespace-only prompt must be rejected");
        assert!(err.to_string().contains("non-empty"));
        harness.shutdown().await;
    }
}
