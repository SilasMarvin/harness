//! `task`: delegate a prompt to a sub-agent and return its final reply.

use async_trait::async_trait;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::OwnedAgents;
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
        let (cx, owner) = cx.with_owned_agents(usize::MAX);
        let _cancel = CancelOwned(owner.clone());
        let result: Result<Content, harness_core::Error> = async {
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
                return Err(ToolError::Execution {
                    message: "sub-agent returned no content".into(),
                }
                .into());
            }
            Ok(out)
        }
        .await;
        let outcomes = owner.cancel_and_wait().await;
        if matches!(result, Err(harness_core::Error::Journal(_))) {
            return result;
        }
        let mut shutdown = false;
        for outcome in outcomes {
            match outcome {
                Err(error @ harness_core::Error::Journal(_)) => return Err(error),
                Err(harness_core::Error::ShutDown) => shutdown = true,
                _ => {}
            }
        }
        if shutdown { Err(harness_core::Error::ShutDown) } else { result }
    }
}

struct CancelOwned(OwnedAgents);
impl Drop for CancelOwned {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Cancellation, shutdown and journal errors pass through unchanged; other errors are reported as
/// the sub-agent's.
fn sub_agent_error(what: &str, e: harness_core::Error) -> harness_core::Error {
    match e {
        harness_core::Error::Cancelled
        | harness_core::Error::ShutDown
        | harness_core::Error::Journal(_) => e,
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

    #[tokio::test]
    async fn dropping_task_call_cancels_its_owned_child() {
        use harness_core::AgentLease;
        use harness_core::Message;
        use harness_core::Policy;
        use harness_core::Session;
        use tokio::sync::Notify;

        struct Wait(Arc<Notify>);
        #[async_trait]
        impl Policy for Wait {
            async fn run(&self, session: Session) -> harness_core::Result<Arc<Message>> {
                self.0.notify_one();
                session.cx().cancel_token().cancelled().await;
                Err(harness_core::Error::Cancelled)
            }
        }

        struct Capture(Arc<Mutex<Option<AgentLease>>>);
        #[async_trait]
        impl Middleware<Spawn> for Capture {
            async fn handle(
                &self,
                req: SpawnReq,
                next: Next<Spawn>,
            ) -> harness_core::Result<AgentHandle> {
                let handle = next.run(req).await?;
                *self.0.lock().unwrap() = Some(handle.lease());
                Ok(handle)
            }
        }

        let captured = Arc::new(Mutex::new(None));
        let started = Arc::new(Notify::new());
        let child = Agent::new(ScriptedProvider::new([]), Arc::new(Wait(started.clone())))
            .layer_spawn(Arc::new(Capture(captured.clone())));
        let tool = TaskTool::new(child);
        let harness = Harness::builder().build();
        let cx = Cx::for_test(&harness);
        let call = tokio::spawn(async move { tool.call(json!({"prompt":"wait"}), cx).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()).await.unwrap();
        // Capture runs before execute returns, so let the TaskTool reach its join.
        tokio::task::yield_now().await;
        call.abort();
        assert!(call.await.err().unwrap().is_cancelled());
        let mut lease = captured.lock().unwrap().take().unwrap();
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), lease.wait()).await.unwrap();
        assert!(matches!(result, Err(harness_core::Error::Cancelled)));
        harness.shutdown().await;
    }

    struct PausedChild {
        returned: Arc<tokio::sync::Notify>,
        lease: Arc<Mutex<Option<harness_core::AgentLease>>>,
    }
    #[async_trait]
    impl Middleware<Spawn> for PausedChild {
        async fn handle(
            &self,
            req: SpawnReq,
            next: Next<Spawn>,
        ) -> harness_core::Result<AgentHandle> {
            let handle = next.run(req).await?;
            *self.lease.lock().unwrap() = Some(handle.lease());
            self.returned.notify_one();
            std::future::pending::<()>().await;
            Ok(handle)
        }
    }

    struct HeldCancellation {
        stopped: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl harness_core::Policy for HeldCancellation {
        async fn run(
            &self,
            session: harness_core::Session,
        ) -> harness_core::Result<Arc<harness_core::Message>> {
            session.cx().cancel_token().cancelled().await;
            self.stopped.notify_one();
            self.release.notified().await;
            Err(harness_core::Error::Cancelled)
        }
    }

    struct ReleaseChild(Arc<tokio::sync::Notify>);
    impl Drop for ReleaseChild {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    async fn paused_task_spawn_cleanup(through_dispatch: bool) {
        let returned = Arc::new(tokio::sync::Notify::new());
        let stopped = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let _release = ReleaseChild(release.clone());
        let lease = Arc::new(Mutex::new(None));
        let child = Agent::new(
            ScriptedProvider::new([]),
            Arc::new(HeldCancellation { stopped: stopped.clone(), release: release.clone() }),
        )
        .layer_spawn(Arc::new(PausedChild { returned: returned.clone(), lease: lease.clone() }));
        let tool = Arc::new(TaskTool::new(child));
        let harness = Harness::builder().build();
        if through_dispatch {
            let parent = Agent::new(
                ScriptedProvider::new([Step::tool_call(
                    "task-parent",
                    "task",
                    json!({"prompt":"wait"}),
                )]),
                Arc::new(Chat),
            )
            .tool(tool);
            let mut parent =
                harness.spawn(parent).prompt("run task fixture").execute().await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), returned.notified())
                .await
                .unwrap();
            parent.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(2), stopped.notified())
                .await
                .unwrap();
            let mut join = Box::pin(parent.join());
            let before_release =
                tokio::time::timeout(std::time::Duration::from_millis(25), &mut join).await;
            release.notify_one();
            assert!(before_release.is_err(), "dispatcher returned before child settlement");
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(2), join).await.unwrap();
            assert!(matches!(result, Err(harness_core::Error::Cancelled)));
        } else {
            let cx = Cx::for_test(&harness);
            let call = tokio::spawn(async move { tool.call(json!({"prompt":"wait"}), cx).await });
            tokio::time::timeout(std::time::Duration::from_secs(2), returned.notified())
                .await
                .unwrap();
            call.abort();
            assert!(call.await.err().unwrap().is_cancelled());
            tokio::time::timeout(std::time::Duration::from_secs(2), stopped.notified())
                .await
                .unwrap();
            release.notify_one();
        }
        let mut lease = lease.lock().unwrap().take().unwrap();
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), lease.wait()).await.unwrap();
        assert!(matches!(result, Err(harness_core::Error::Cancelled)));
        tokio::time::timeout(std::time::Duration::from_secs(2), harness.shutdown()).await.unwrap();
    }

    #[tokio::test]
    async fn direct_task_abort_owns_child_before_spawn_middleware_returns() {
        paused_task_spawn_cleanup(false).await;
    }
    #[tokio::test]
    async fn dispatcher_abort_waits_for_child_paused_in_spawn_middleware() {
        paused_task_spawn_cleanup(true).await;
    }

    #[tokio::test]
    async fn descendant_journal_failure_takes_precedence_over_child_shutdown() {
        struct SpawnDescendant(Agent);
        #[async_trait]
        impl harness_core::Policy for SpawnDescendant {
            async fn run(
                &self,
                session: harness_core::Session,
            ) -> harness_core::Result<Arc<harness_core::Message>> {
                session.cx().spawn(self.0.clone()).execute().await?;
                Err(harness_core::Error::ShutDown)
            }
        }

        let journal = harness_testing::MemoryJournal::new();
        let harness = Harness::builder().journal(journal.clone()).build();
        let mut events = harness.subscribe();
        let stopped = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let _release = ReleaseChild(release.clone());
        let descendant = Agent::new(
            ScriptedProvider::new([]),
            Arc::new(HeldCancellation { stopped: stopped.clone(), release: release.clone() }),
        );
        let child = Agent::new(ScriptedProvider::new([]), Arc::new(SpawnDescendant(descendant)));
        let tool = TaskTool::new(child);
        let cx = Cx::for_test(&harness);
        let call = tokio::spawn(async move { tool.call(json!({"prompt":"delegate"}), cx).await });

        let child_finish = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let event = events.recv().await.unwrap();
                if let Some(finished) = event.as_any().downcast_ref::<harness_core::AgentFinished>()
                {
                    break finished.error.clone();
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(child_finish, Some(harness_core::Error::ShutDown.to_string()));
        tokio::time::timeout(std::time::Duration::from_secs(2), stopped.notified()).await.unwrap();
        journal.fail_after(0);
        release.notify_one();

        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), call).await.unwrap().unwrap();
        assert!(
            matches!(result, Err(harness_core::Error::Journal(ref error)) if error.contains("injected failure")),
            "a descendant's failed finish must outrank its parent's shutdown: {result:?}"
        );
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn spawn_journal_failure_takes_precedence_over_owned_child_shutdown() {
        struct ShutDown;
        #[async_trait]
        impl harness_core::Policy for ShutDown {
            async fn run(
                &self,
                _: harness_core::Session,
            ) -> harness_core::Result<Arc<harness_core::Message>> {
                Err(harness_core::Error::ShutDown)
            }
        }

        struct FailAfterSpawn;
        #[async_trait]
        impl Middleware<Spawn> for FailAfterSpawn {
            async fn handle(
                &self,
                req: SpawnReq,
                next: Next<Spawn>,
            ) -> harness_core::Result<AgentHandle> {
                let mut child = next.run(req).await?;
                assert!(matches!(child.join().await, Err(harness_core::Error::ShutDown)));
                Err(harness_core::Error::Journal("spawn middleware durable failure".into()))
            }
        }

        let harness = Harness::builder().build();
        let child = Agent::new(ScriptedProvider::new([]), Arc::new(ShutDown))
            .layer_spawn(Arc::new(FailAfterSpawn));
        let tool = TaskTool::new(child);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tool.call(json!({"prompt":"delegate"}), Cx::for_test(&harness)),
        )
        .await
        .unwrap();
        assert!(
            matches!(result, Err(harness_core::Error::Journal(ref error)) if error == "spawn middleware durable failure"),
            "child cleanup must preserve the primary journal failure: {result:?}"
        );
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
