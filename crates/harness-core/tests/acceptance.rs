//! End-to-end tests for the harness-core runtime.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::PanicTool;
use common::SlowTool;
use common::ToolLoop;
use harness_core::Agent;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Provider;
use harness_core::Record;
use harness_core::Result;
use harness_core::Role;
use harness_core::Spawn;
use harness_core::SpawnReq;
use harness_core::ToolCall;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::render_text;
use harness_core::transcript;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn tool_round_trip() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("call_1", "echo", json!({"text": "ping"})),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut agent = Agent::new(provider, Arc::new(ToolLoop));
    agent = agent.tool(Arc::new(EchoTool));
    let mut handle = harness.spawn(agent).prompt("use echo").execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    let text: String = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "done");
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_valid_and_unknown_tool_in_one_turn_produces_one_message_per_result() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_calls(vec![("c1", "echo", json!({"text": "hi"})), ("c2", "ghost", json!({}))]),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(EchoTool));
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let mut handle = harness.spawn(agent).prompt("do both").execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    assert_eq!(
        msg.content
            .iter()
            .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
            .map(|t| t.text.clone())
            .collect::<Vec<_>>(),
        vec!["done"]
    );

    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    let mut tool_appends = 0;
    let mut appended_blocks: Vec<(String, bool)> = Vec::new();
    for ev in &events {
        if let Event::MessageAppended(ma) = ev.as_ref()
            && ma.message.role == harness_core::Role::Tool
        {
            tool_appends += 1;
            for b in &ma.message.content {
                if let Some(tr) = b.as_any().downcast_ref::<harness_core::ToolResult>() {
                    appended_blocks.push((tr.id.clone(), tr.is_error));
                }
            }
        }
    }
    assert_eq!(tool_appends, 2, "each settled result has one MessageAppended, got {tool_appends}");
    assert!(
        appended_blocks.iter().any(|(id, ok)| id == "c1" && !*ok)
            && appended_blocks.iter().any(|(id, ok)| id == "c2" && *ok),
        "expected c1 (valid) and c2 (unknown tool) across the tool messages, got {appended_blocks:?}"
    );

    let mut completed: Vec<(String, bool)> = events
        .iter()
        .filter_map(|ev| match ev.as_ref() {
            Event::ToolCallCompleted(e) => Some(e),
            _ => None,
        })
        .map(|c| (c.tool_use.clone(), c.is_error))
        .collect();
    completed.sort();
    assert_eq!(
        completed,
        vec![("c1".to_string(), false), ("c2".to_string(), true)],
        "expected exactly one ToolCallCompleted per call"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_panic_isolated() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("call_1", "boom", json!({})),
        Step::text("survived"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(PanicTool));
    let mut handle = harness.spawn(agent).prompt("explode").execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    let text: String = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "survived");
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_error_surfaces_as_is_error_result() {
    use async_trait::async_trait;
    use harness_core::Cx;
    use harness_core::DynTool;
    use harness_core::Result;
    use harness_core::ToolSpec;

    struct ErrTool;
    #[async_trait]
    impl DynTool for ErrTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "errtool".into(),
                description: "Always fail.".into(),
                schema: json!({"type": "object"}),
            }
        }
        fn output_schema(&self) -> serde_json::Value {
            json!({})
        }
        async fn invoke(&self, _: serde_json::Value, _: Cx) -> Result<ToolValue, ToolError> {
            Err(ToolError::message("oops"))
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "errtool", json!({})),
        Step::text("recovered"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(ErrTool));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    assert_eq!(
        msg.content
            .iter()
            .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
            .map(|t| t.text.clone())
            .collect::<Vec<_>>(),
        vec!["recovered"]
    );
}

/// Declares a required `text`, and returns whatever input it got.
struct Strict;

#[async_trait]
impl DynTool for Strict {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "strict".into(),
            description: "Return the input.".into(),
            schema: json!({"type": "object", "required": ["text"], "properties": {"text": {"type": "string"}}}),
        }
    }
    fn output_schema(&self) -> serde_json::Value {
        json!({})
    }
    async fn invoke(&self, input: serde_json::Value, _cx: Cx) -> Result<ToolValue, ToolError> {
        Ok(ToolValue::text(input.to_string()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn core_does_not_validate_tool_input() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "strict", json!({})),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(Strict));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    let (text, is_error) = last_tool_result(&provider);
    assert!(!is_error);
    assert_eq!(text, "{}");
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_input_that_is_not_an_object_is_rejected_with_the_raw_arguments() {
    let long = "x".repeat(500);
    for (raw, expected) in [
        (json!("{\"text\": \"unterminated"), "{\"text\": \"unterminated".to_string()),
        (json!(long), format!("{}...", "x".repeat(200))),
        (json!([1, 2]), "[1,2]".to_string()),
    ] {
        let provider = Arc::new(ScriptedProvider::new(vec![
            Step::tool_call("c1", "echo", raw.clone()),
            Step::text("done"),
        ]));
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let agent = Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(EchoTool));
        harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
        let (text, is_error) = last_tool_result(&provider);
        assert!(is_error, "{raw}");
        assert_eq!(
            text,
            format!("invalid tool arguments: expected a JSON object, got: {expected}")
        );
        harness.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_tool_calls_run_concurrently() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_calls(vec![("a", "slow", json!({})), ("b", "slow", json!({}))]),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(ToolLoop))
        .tool(Arc::new(SlowTool { delay: Duration::from_millis(150) }));
    let start = std::time::Instant::now();
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let msg = handle.join().await.unwrap();
    let elapsed = start.elapsed();
    let text: String = msg
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect();
    assert_eq!(text, "done");
    assert!(
        elapsed < Duration::from_millis(280),
        "two parallel 150ms tools should overlap, took {elapsed:?}"
    );
    eprintln!("elapsed = {elapsed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn message_appended_fold_reconstructs_history() {
    let provider = Arc::new(ScriptedProvider::new(vec![Step::text("hello")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let rx = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let agent = Agent::new(provider, Arc::new(ToolLoop));
    let mut handle = harness.spawn(agent).prompt("hi").execute().await.unwrap();
    let _ = handle.join().await.unwrap();

    let events = harness_testing::drain_bus(rx, 1, Duration::from_secs(3)).await;
    let records: Vec<Record> = events
        .into_iter()
        .enumerate()
        .map(|(i, ev)| Record { seq: i as u64, ts_millis: 0, event: ev })
        .collect();
    let msgs = transcript(records);
    assert!(msgs.len() >= 2, "expected at least User+Assistant, got {}", msgs.len());
    assert_eq!(msgs[0].role, harness_core::Role::User);
    assert_eq!(msgs[1].role, harness_core::Role::Assistant);
    let last_text = msgs[1]
        .content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<harness_core::Text>())
        .map(|t| t.text.clone())
        .collect::<String>();
    assert_eq!(last_text, "hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn model_middleware_error_fails_agent() {
    struct PassthroughSpawn;
    #[async_trait]
    impl Middleware<Spawn> for PassthroughSpawn {
        async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
            next.run(req).await
        }
    }

    struct TurnLimit;
    #[async_trait]
    impl Middleware<ModelCall> for TurnLimit {
        async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
            if req.cx.turn() >= 1 {
                return Err(harness_core::Error::BudgetExceeded {
                    limit: harness_core::Limit::Turns,
                    max: 0,
                    spent: 0,
                });
            }
            next.run(req).await
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", json!({"text": "a"})),
        Step::text("b"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(EchoTool))
        .layer_model(Arc::new(TurnLimit))
        .layer_spawn(Arc::new(PassthroughSpawn));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let result = handle.join().await;
    assert!(
        matches!(result, Err(harness_core::Error::BudgetExceeded { .. })),
        "expected budget error, got {:?}",
        result.map(|m| m.text())
    );
    assert_eq!(provider.calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn middleware_order_is_runtime_then_agent() {
    struct Record(&'static str, Arc<Mutex<Vec<&'static str>>>);
    #[async_trait]
    impl Middleware<ModelCall> for Record {
        async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
            self.1.lock().unwrap().push(self.0);
            next.run(req).await
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::builder(Arc::new(NoopJournal))
        .layer_model(Arc::new(Record("runtime-1", log.clone())))
        .layer_model(Arc::new(Record("runtime-2", log.clone())))
        .build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new([Step::text("ok")])), Arc::new(ToolLoop))
        .layer_model(Arc::new(Record("agent-1", log.clone())))
        .layer_model(Arc::new(Record("agent-2", log.clone())));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["runtime-1", "runtime-2", "agent-1", "agent-2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_layer_spawn_middleware_adds_runs_innermost() {
    struct Record(&'static str, Arc<Mutex<Vec<&'static str>>>);
    #[async_trait]
    impl Middleware<ModelCall> for Record {
        async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
            self.1.lock().unwrap().push(self.0);
            next.run(req).await
        }
    }
    struct AddLayer(Arc<Mutex<Vec<&'static str>>>);
    #[async_trait]
    impl Middleware<Spawn> for AddLayer {
        async fn handle(&self, mut req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
            req.agent = req.agent.layer_model(Arc::new(Record("from-spawn", self.0.clone())));
            next.run(req).await
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::builder(Arc::new(NoopJournal))
        .layer_spawn(Arc::new(AddLayer(log.clone())))
        .layer_model(Arc::new(Record("runtime", log.clone())))
        .build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new([Step::text("ok")])), Arc::new(ToolLoop))
        .layer_model(Arc::new(Record("agent", log.clone())));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["runtime", "agent", "from-spawn"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn model_middleware_can_fall_back_to_another_provider() {
    struct Fallback(Arc<dyn Provider>);
    #[async_trait]
    impl Middleware<ModelCall> for Fallback {
        async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
            match next.clone().run(req.clone()).await {
                Err(harness_core::Error::Provider(_)) => {
                    next.run(ModelCallReq { provider: self.0.clone(), ..req }).await
                }
                other => other,
            }
        }
    }

    let primary = Arc::new(ScriptedProvider::new([Step::error("overloaded")]));
    let backup = Arc::new(ScriptedProvider::new([Step::text("from backup")]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(primary.clone(), Arc::new(ToolLoop))
        .layer_model(Arc::new(Fallback(backup.clone())));
    let msg = harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    assert_eq!(msg.text(), "from backup");
    assert_eq!(primary.calls(), 1);
    assert_eq!(backup.calls(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_middleware_sees_unknown_tools_and_can_alias_or_answer() {
    struct AliasAndAnswer;
    #[async_trait]
    impl Middleware<ToolCall> for AliasAndAnswer {
        async fn handle(
            &self,
            mut req: ToolCallReq,
            next: Next<ToolCall>,
        ) -> Result<ToolValue, ToolError> {
            match req.name.as_str() {
                "say" => {
                    req.name = "echo".into();
                    next.run(req).await
                }
                "clock" => Ok(ToolValue::text("noon")),
                _ => next.run(req).await,
            }
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_calls(vec![
            ("c1", "say", json!({"text": "hi"})),
            ("c2", "clock", json!({})),
            ("c3", "ghost", json!({})),
        ]),
        Step::text("done"),
    ]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(EchoTool))
        .layer_tool(Arc::new(AliasAndAnswer));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();

    let requests = provider.requests();
    let mut results: Vec<(String, String, bool)> = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        .map(|r| (r.id.clone(), render_text(&r.content), r.is_error))
        .collect();
    results.sort();
    assert_eq!(
        results,
        vec![
            ("c1".into(), "echoed: hi".into(), false),
            ("c2".into(), "noon".into(), false),
            ("c3".into(), "unknown tool: ghost; the available tools are echo".into(), true),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_extensions_reach_tools_in_every_agent() {
    struct Greeting(&'static str);

    struct ReadGreeting;
    #[async_trait]
    impl DynTool for ReadGreeting {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "greeting".into(),
                description: "Return a greeting.".into(),
                schema: json!({"type": "object"}),
            }
        }
        fn output_schema(&self) -> serde_json::Value {
            json!({})
        }
        async fn invoke(&self, _: serde_json::Value, cx: Cx) -> Result<ToolValue, ToolError> {
            let greeting = cx.extension::<Greeting>().map_or("missing", |g| g.0);
            Ok(ToolValue::text(greeting))
        }
    }

    /// Spawns `agent` as a sub-agent via `cx.spawn` and returns its final text.
    struct Delegate(Agent);
    #[async_trait]
    impl DynTool for Delegate {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "delegate".into(),
                description: "Delegate to a sub-agent.".into(),
                schema: json!({"type": "object"}),
            }
        }
        fn output_schema(&self) -> serde_json::Value {
            json!({})
        }
        async fn invoke(&self, _: serde_json::Value, cx: Cx) -> Result<ToolValue, ToolError> {
            let msg = cx
                .spawn(self.0.clone(), Lifetime::Call)
                .prompt("go")
                .execute()
                .await?
                .join()
                .await?;
            Ok(ToolValue::text(msg.text()))
        }
    }

    let sub_provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("s1", "greeting", json!({})),
        Step::text("sub done"),
    ]));
    let sub = Agent::new(sub_provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(ReadGreeting));

    let provider = Arc::new(ScriptedProvider::new(vec![
        Step::tool_calls(vec![("c1", "greeting", json!({})), ("c2", "delegate", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(ReadGreeting))
        .tool(Arc::new(Delegate(sub)));
    let harness = Harness::builder(Arc::new(NoopJournal)).extension(Greeting("hello")).build();
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();

    let requests = provider.requests();
    let greeting = requests[1]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
        .find(|r| r.id == "c1")
        .unwrap();
    assert_eq!(render_text(&greeting.content), "hello");

    let (sub_text, sub_error) = last_tool_result(&sub_provider);
    assert!(!sub_error);
    assert_eq!(sub_text, "hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_middleware_sees_parent_and_depth() {
    type SpawnLog = Arc<Mutex<Vec<(Option<AgentId>, u32)>>>;
    struct RecordSpawn(SpawnLog);
    #[async_trait]
    impl Middleware<Spawn> for RecordSpawn {
        async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
            self.0.lock().unwrap().push((req.lineage().parent(), req.lineage().depth()));
            next.run(req).await
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let harness = Harness::builder(Arc::new(NoopJournal))
        .layer_spawn(Arc::new(RecordSpawn(log.clone())))
        .build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ToolLoop));
    let cx = harness_core::Cx::for_test(&harness);
    let parent = cx.agent_id();
    let handle = cx.spawn(agent, Lifetime::Agent).prompt("go").execute().await.unwrap();
    drop(handle);
    assert_eq!(*log.lock().unwrap(), vec![(Some(parent), cx.lineage().depth() + 1)]);
    harness.shutdown().await;
}

/// Text and error flag of the first tool result in the last request `provider` received.
fn last_tool_result(provider: &ScriptedProvider) -> (String, bool) {
    let requests = provider.requests();
    let last = requests.last().unwrap().messages.last().unwrap().clone();
    let result = last.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    (render_text(&result.content), result.is_error)
}

#[test]
fn unknown_event_fallback() {
    // A journal line whose event tag is not registered loads as `UnknownEvent { tag, data }`.
    let agent = AgentId::new();
    let event_data = json!({"event": "missing_event", "agent": agent, "x": 42, "y": "z"});
    let line = json!({"seq": 0, "ts_millis": 0, "event": event_data}).to_string();
    let record: Record = serde_json::from_str(&line).unwrap();
    let Event::Unknown(unknown) = &*record.event else {
        panic!("an unregistered tag must load as UnknownEvent");
    };
    assert_eq!(unknown.tag(), "missing_event", "tag captured from the JSON");
    assert_eq!(unknown.data()["x"], 42);
    assert_eq!(serde_json::to_string(&record).unwrap(), line, "serializes back unchanged");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_mid_tool() {
    // Cancelling mid-dispatch must yield Err(Cancelled) and abort the
    // in-flight tool task within a small deadline.
    let provider = Arc::new(ScriptedProvider::new(vec![Step::tool_call("c1", "slow", json!({}))]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider, Arc::new(ToolLoop))
        .tool(Arc::new(SlowTool { delay: Duration::from_secs(5) }));
    let mut handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(2), handle.join()).await;
    let result = match joined {
        Ok(r) => r,
        Err(_) => panic!("cancel did not propagate within 2s; the tool task is stuck"),
    };
    let err = result.expect_err("cancel must surface as an error");
    let msg = err.to_string();
    assert!(
        msg.contains("cancelled") || msg.contains("Cancelled"),
        "expected cancelled error, got: {msg}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_resume_replays_journal_into_history() {
    // A journal-recorded run, projected through `MessageAppended`, yields the starting history of
    // the agent resumed from it.
    let provider1 = Arc::new(ScriptedProvider::new(vec![
        Step::tool_call("c1", "echo", json!({"text": "ping"})),
        Step::text("done-1"),
    ]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let agent1 = Agent::new(provider1, Arc::new(ToolLoop)).tool(Arc::new(EchoTool));
    let mut handle1 = harness.spawn(agent1).prompt("go").execute().await.unwrap();
    let id = handle1.id();
    handle1.join().await.unwrap();

    let spawned = journal
        .events_of(id)
        .into_iter()
        .find_map(|e| match e.as_ref() {
            Event::AgentSpawned(s) => Some(s.lineage.parent()),
            _ => None,
        })
        .expect("AgentSpawned is journaled");
    assert!(spawned.is_none(), "a root spawn has no parent");

    let agent2 = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ToolLoop));
    let handle2 = harness.resume(id, agent2).execute().await.unwrap();
    let history = handle2.snapshot().history.clone();
    assert_eq!(history.len(), 4, "user, tool use, tool result, final reply");
    assert_eq!(history.last().unwrap().text(), "done-1");
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_without_seed_starts_with_only_the_instructions() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new(Vec::new())), Arc::new(ToolLoop));
    let handle = harness.spawn(agent.clone()).execute().await.unwrap();
    assert!(handle.snapshot().history.is_empty());

    let handle = harness.spawn(agent.instructions("be brief")).execute().await.unwrap();
    let history = handle.snapshot().history.clone();
    assert_eq!(history.len(), 1);
    assert_eq!((history[0].role, history[0].text()), (Role::System, "be brief".to_string()));
    harness.shutdown().await;
}
