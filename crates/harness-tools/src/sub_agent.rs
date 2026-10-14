//! [`TaskTool`]: delegate a prompt to a sub-agent and return its final reply.

use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Lifetime;
use harness_core::Role;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;

use crate::error::execution_failed;
use crate::error::failed;
use crate::error::invalid_arguments;

/// What a [`TaskTool`] takes.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskInput {
    /// What the sub-agent should do, self-contained: it sees nothing else of this conversation.
    pub prompt: String,
}

/// What a [`TaskTool`] returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TaskOutput {
    /// The sub-agent's id.
    #[schemars(with = "String")]
    pub agent_id: AgentId,
    /// The sub-agent's final message, as [`render_text`](harness_core::render_text) shows it.
    pub reply: String,
}

/// A tool that delegates to sub-agents. Each call spawns a copy of `agent` as a sub-agent of the
/// caller, prompts it with the call's `prompt`, and returns its id and final message,
/// `{"agent_id":…,"reply":…}` ([`TaskOutput`]).
///
/// A sub-agent that cannot be spawned, or whose final message has no text, fails the call with a
/// message. One that fails fails the call with a structured failure,
/// `{"kind":"sub_agent_failed","agent_id":…,"error":…,"last_reply":…}`, where `last_reply` is the
/// text of its last assistant message that had any, or null. A cancelled or shut down sub-agent
/// stops the call instead. The sub-agent runs with whatever tools `agent` holds, unconfined, with
/// the host process's authority.
pub struct TaskTool {
    name: String,
    description: String,
    agent: Agent,
}

impl TaskTool {
    /// A tool named `name` that delegates to sub-agents configured as `agent`. The model sees
    /// `description`, which should say what the sub-agent is for and what its prompt must hold.
    pub fn new(name: impl Into<String>, description: impl Into<String>, agent: Agent) -> Self {
        Self { name: name.into(), description: description.into(), agent }
    }
}

impl Tool for TaskTool {
    type Input = TaskInput;
    type Output = TaskOutput;

    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    async fn call(&self, input: TaskInput, cx: Cx) -> Result<TaskOutput, ToolError> {
        let TaskInput { prompt } = input;
        if prompt.trim().is_empty() {
            return Err(invalid_arguments("prompt must be non-empty"));
        }
        let mut handle =
            cx.spawn(self.agent.clone(), Lifetime::Call).prompt(prompt).execute().await.map_err(
                |e| match e {
                    harness_core::Error::Cancelled | harness_core::Error::ShutDown => {
                        ToolError::from(e)
                    }
                    e => execution_failed(format!("could not spawn the sub-agent: {e}")),
                },
            )?;
        let message = match handle.join().await {
            Ok(message) => message,
            Err(e @ (harness_core::Error::Cancelled | harness_core::Error::ShutDown)) => {
                return Err(e.into());
            }
            Err(e) => {
                let last_reply = handle
                    .snapshot()
                    .history
                    .iter()
                    .rev()
                    .filter(|message| message.role == Role::Assistant)
                    .map(|message| message.text())
                    .find(|text| !text.is_empty());
                let failure = json!({
                    "kind": "sub_agent_failed",
                    "agent_id": handle.id(),
                    "error": e.to_string(),
                    "last_reply": last_reply,
                });
                return Err(failed(failure));
            }
        };

        let reply = message.text();
        if reply.is_empty() {
            return Err(execution_failed("the sub-agent's final message has no text"));
        }
        Ok(TaskOutput { agent_id: handle.id(), reply })
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use harness_core::AgentHandle;
    use harness_core::CancelCause;
    use harness_core::Content;
    use harness_core::Cx;
    use harness_core::DynTool;
    use harness_core::Harness;
    use harness_core::Json;
    use harness_core::Message;
    use harness_core::Middleware;
    use harness_core::ModelCall;
    use harness_core::ModelCallReq;
    use harness_core::Next;
    use harness_core::NoopJournal;
    use harness_core::Outcome;
    use harness_core::Policy;
    use harness_core::Session;
    use harness_core::Spawn;
    use harness_core::SpawnReq;
    use harness_core::Text;
    use harness_core::Thinking;
    use harness_core::ToolValue;
    use harness_policies::Chat;
    use harness_testing::ScriptedProvider;
    use harness_testing::Step;
    use serde_json::json;

    use super::*;

    #[test]
    fn task_tool_has_the_name_and_description_it_is_given() {
        let provider = Arc::new(ScriptedProvider::new([]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())));
        let tool = TaskTool::new("review", "Review a draft passed in full.", agent);
        assert_eq!(tool.name(), "review");
        assert_eq!(tool.description(), "Review a draft passed in full.");
    }

    #[test]
    fn task_schema_requires_prompt() {
        let provider = Arc::new(ScriptedProvider::new([]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())));
        let schema = TaskTool::new("task", "Delegate a task.", agent).schema();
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

        let sub_provider = Arc::new(ScriptedProvider::new(vec![Step::text("sub-agent reply")]));

        let sub = Agent::new(sub_provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())))
            .params(Default::default())
            .layer_model(sub_mw.clone());

        let task = Arc::new(TaskTool::new("task", "Delegate a task.", sub));

        // The parent provider yields a `task` tool call on the first
        // model call, then a plain text reply on the second.
        let parent_provider = Arc::new(ScriptedProvider::new(vec![
            Step::tool_call("test-call-id", "task", json!({ "prompt": "do the thing" })),
            Step::text("parent done"),
        ]));

        let parent =
            Agent::new(parent_provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())))
                .params(Default::default())
                .tool(task);

        let harness = Harness::builder(Arc::new(NoopJournal))
            .layer_model(Arc::new(ParentMw(parent_hits.clone())))
            .build();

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

        let sub_provider = Arc::new(ScriptedProvider::new(vec![Step::text("sub-agent reply")]));

        let sub = Agent::new(sub_provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())))
            .layer_spawn(sub_mw.clone());

        let task = Arc::new(TaskTool::new("task", "Delegate a task.", sub));

        let parent_provider = Arc::new(ScriptedProvider::new(vec![
            Step::tool_call("test-call-id", "task", json!({ "prompt": "do it" })),
            Step::text("parent done"),
        ]));

        let parent =
            Agent::new(parent_provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())))
                .params(Default::default())
                .tool(task);

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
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
        let provider = Arc::new(ScriptedProvider::new([]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())))
            .layer_spawn(budget);

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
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
        let provider = Arc::new(ScriptedProvider::new(vec![Step::text("sub-agent reply")]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())));
        let tool = TaskTool::new("task", "Delegate a task.", agent);

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let out = tool.invoke(json!({ "prompt": "do the thing" }), cx).await.expect("task call");
        assert_eq!(out.to_json().unwrap()["reply"], "sub-agent reply");
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workers_sharing_a_keyed_provider_each_follow_their_own_script() {
        let provider = Arc::new(ScriptedProvider::keyed(
            |request| request.messages[0].text(),
            [
                (
                    "go",
                    vec![
                        Step::tool_calls([
                            ("t1", "task", json!({ "prompt": "a" })),
                            ("t2", "task", json!({ "prompt": "b" })),
                        ]),
                        Step::text("done"),
                    ],
                ),
                ("a", vec![Step::text("did a")]),
                ("b", vec![Step::text("did b")]),
            ],
        ));
        let worker =
            Agent::new(provider.clone(), Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())));
        let main =
            Agent::new(provider.clone(), Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())))
                .tool(Arc::new(TaskTool::new("task", "Delegate a task.", worker)));

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let mut handle = harness.spawn(main).prompt("go").execute().await.unwrap();
        assert_eq!(handle.join().await.unwrap().text(), "done");
        let requests = provider.requests();
        let last = requests.iter().rfind(|r| r.messages[0].text() == "go").unwrap();
        let mut results: Vec<(String, String)> = last
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| b.as_any().downcast_ref::<harness_core::ToolResult>())
            .map(|r| {
                let output: serde_json::Value =
                    serde_json::from_str(&harness_core::render_text(&r.content)).unwrap();
                (r.id.clone(), output["reply"].as_str().unwrap().to_string())
            })
            .collect();
        results.sort();
        assert_eq!(results, [("t1".into(), "did a".into()), ("t2".into(), "did b".into())]);
        assert_eq!(provider.calls(), 4);
        harness.shutdown().await;
    }

    /// The JSON a failed call shows the model.
    fn failure(error: ToolError) -> serde_json::Value {
        match error {
            ToolError::Failed(ToolValue::Json(value)) => value,
            error => panic!("expected a JSON failure, got {error:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_sub_agent_fails_the_call_with_its_error_and_last_reply() {
        let provider = Arc::new(ScriptedProvider::new(vec![Step::error("upstream 503")]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())));
        let tool = TaskTool::new("task", "Delegate a task.", agent);

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let error = tool
            .invoke(json!({ "prompt": "x" }), Cx::for_test(&harness))
            .await
            .expect_err("provider error must surface");
        let value = failure(error);
        assert_eq!(value["kind"], "sub_agent_failed");
        assert!(value["agent_id"].as_str().is_some_and(|id| !id.is_empty()), "{value}");
        assert!(value["error"].as_str().unwrap().contains("upstream 503"), "{value}");
        assert_eq!(value["last_reply"], serde_json::Value::Null);

        let provider = Arc::new(ScriptedProvider::new(vec![
            Step::tool_call("c1", "echo", json!({"text": "a"})).with_text("halfway there"),
            Step::tool_call("c2", "echo", json!({"text": "b"})),
            Step::error("upstream 503"),
        ]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())))
            .tool(Arc::new(harness_testing::EchoTool));
        let tool = TaskTool::new("task", "Delegate a task.", agent);
        let error = tool
            .invoke(json!({ "prompt": "x" }), Cx::for_test(&harness))
            .await
            .expect_err("provider error must surface");
        assert_eq!(failure(error)["last_reply"], "halfway there");
        harness.shutdown().await;
    }

    /// Replies with reasoning, text and JSON, and keeps its agent's id.
    #[derive(Default)]
    struct Reports(Mutex<Option<harness_core::AgentId>>);

    #[async_trait]
    impl Policy for Reports {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "Reports".into()
        }

        async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
            *self.0.lock().unwrap() = Some(session.cx().agent_id());
            let content: Content = vec![
                Box::new(Thinking { text: "private".into(), signature: None }),
                Box::new(Text { text: "done".into() }),
                Box::new(Json { value: json!({"passed": 3}) }),
            ];
            Ok(Arc::new(Message::new(Role::Assistant, content)))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_returns_the_sub_agents_id_and_final_message_as_text() {
        let reports = Arc::new(Reports::default());
        let agent = Agent::new(Arc::new(ScriptedProvider::new([])), reports.clone());
        let tool = TaskTool::new("task", "Delegate a task.", agent);
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let out = tool.invoke(json!({ "prompt": "x" }), Cx::for_test(&harness)).await.unwrap();
        let id = reports.0.lock().unwrap().expect("the sub-agent ran").to_string();
        assert_eq!(
            out.to_json().unwrap(),
            json!({"agent_id": id, "reply": "done\n{\"passed\":3}"})
        );
        harness.shutdown().await;
    }

    /// Says it started, then waits until cancelled.
    struct Waits(Arc<tokio::sync::Notify>);

    #[async_trait]
    impl Policy for Waits {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "Waits".into()
        }

        async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
            self.0.notify_one();
            session.cx().cancel_token().cancelled().await;
            Err(harness_core::Error::Cancelled)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_sub_agent_stops_the_call() {
        let started = Arc::new(tokio::sync::Notify::new());
        let agent =
            Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Waits(started.clone())));
        let tool = TaskTool::new("task", "Delegate a task.", agent);
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let call = tool.invoke(json!({ "prompt": "x" }), cx.clone());
        let (result, ()) = tokio::join!(call, async {
            started.notified().await;
            cx.cancel(cx.agent_id()).unwrap();
        });
        assert!(matches!(result, Err(ToolError::Cancelled(CancelCause::Cancelled))), "{result:?}");
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_fails_when_the_sub_agent_cannot_be_spawned() {
        let agent = Agent::new(
            Arc::new(ScriptedProvider::new([])),
            Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())),
        );
        let tool = TaskTool::new("task", "Delegate a task.", agent);

        let budget = Arc::new(harness_middleware::Budget::new().max_depth(0));
        let harness = Harness::builder(Arc::new(NoopJournal)).layer_spawn(budget).build();
        let cx = Cx::for_test(&harness);
        let err = tool.invoke(json!({ "prompt": "x" }), cx).await.expect_err("spawn must fail");
        let msg = err.to_string();
        assert!(msg.starts_with("execution failed: could not spawn the sub-agent:"), "{msg}");
        assert!(msg.contains("depth"), "the cause must be kept: {msg}");
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_rejects_missing_prompt() {
        let provider = Arc::new(ScriptedProvider::new([]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())));
        let tool = TaskTool::new("task", "Delegate a task.", agent);

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let err = tool.invoke(json!({}), cx).await.expect_err("missing prompt must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("missing field") || msg.contains("prompt"),
            "expected serde-style error mentioning prompt, got: {msg}",
        );
        harness.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_rejects_empty_prompt() {
        let provider = Arc::new(ScriptedProvider::new([]));
        let agent = Agent::new(provider, Arc::new(Chat::new(NonZeroUsize::new(16).unwrap())));
        let tool = TaskTool::new("task", "Delegate a task.", agent);

        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let err = tool
            .invoke(json!({ "prompt": "   " }), cx)
            .await
            .expect_err("whitespace-only prompt must be rejected");
        assert!(err.to_string().contains("non-empty"));
        harness.shutdown().await;
    }
}
