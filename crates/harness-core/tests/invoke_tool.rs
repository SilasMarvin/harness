//! `Cx::invoke_tool`: tools calling other tools through the agent's tool chain.

mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use common::ToolLoop;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::NoopJournal;
use harness_core::event::*;
use harness_core::middleware::*;
use harness_core::*;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use harness_testing::transcript;
use serde_json::Value;
use serde_json::json;

/// Calls the tool named in its input from its own set, and returns that tool's result.
struct Program(Arc<ToolSet>);

#[async_trait]
impl DynTool for Program {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "program".into(),
            description: "Call another tool.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let name = input["tool"].as_str().unwrap_or_default();
        cx.invoke_tool(self.0.clone(), name, input["input"].clone()).await
    }
}

/// A tool call as middleware saw it.
#[derive(Clone, Debug, PartialEq)]
struct Call {
    id: String,
    depth: u32,
    /// The model tool use its `Cx` serves.
    tool_use: Option<String>,
    name: String,
}

/// Records every call.
#[derive(Default)]
struct Calls(Mutex<Vec<Call>>);

#[async_trait]
impl Middleware<ToolCall> for Calls {
    async fn handle(
        &self,
        req: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        let call = Call {
            id: req.id().to_string(),
            depth: req.cx.tool_depth(),
            tool_use: req.cx.tool_use_id().map(str::to_string),
            name: req.name.clone(),
        };
        self.0.lock().unwrap().push(call);
        next.run(req).await
    }
}

fn program(calls: &Arc<Calls>, input: Value) -> (Agent, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "program", input)]),
        Step::text("done"),
    ]));
    let tools = Arc::new(ToolSet::new(vec![Arc::new(EchoTool)]).unwrap());
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop))
        .tool(Arc::new(Program(tools)))
        .layer_tool(calls.clone());
    (agent, provider)
}

#[tokio::test]
async fn a_nested_call_runs_through_the_tool_chain_and_stays_out_of_the_history() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let calls = Arc::new(Calls::default());
    let (agent, provider) = program(&calls, json!({"tool": "echo", "input": {"text": "nested"}}));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;

    let calls = calls.0.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    let call = |id: &str, depth, name: &str| Call {
        id: id.into(),
        depth,
        tool_use: Some("c1".into()),
        name: name.into(),
    };
    assert_eq!(calls[0], call("c1", 0, "program"));
    assert_eq!(calls[1], call(&calls[1].id, 1, "echo"));
    assert_ne!(calls[1].id, "c1");

    let requests = provider.requests();
    let result = requests[1].messages.last().unwrap().content[0].as_tool_result().unwrap();
    assert_eq!((result.id.as_str(), render_text(&result.content)), ("c1", "echoed: nested".into()));
    assert_eq!(requests[1].messages.len(), 3, "user, tool use, one tool result");
    let invoked = ToolCallOrigin::Invoked { parent_call: Some("c1".into()) };
    let expected = [
        ("started", "c1".to_string(), ToolCallOrigin::Model),
        ("started", calls[1].id.clone(), invoked.clone()),
        ("completed", calls[1].id.clone(), invoked),
        ("completed", "c1".to_string(), ToolCallOrigin::Model),
    ];
    assert_eq!(tool_calls(&mut events).await, expected);
}

/// The tool-call events a subscription receives until it ends, as (kind, id, origin).
async fn tool_calls(events: &mut Events) -> Vec<(&'static str, String, ToolCallOrigin)> {
    let mut seen = Vec::new();
    while let Ok(event) = events.recv().await {
        match event.as_ref() {
            Event::ToolCallStarted(e) => {
                seen.push(("started", e.tool_use.clone(), e.origin.clone()))
            }
            Event::ToolCallCompleted(e) => {
                seen.push(("completed", e.tool_use.clone(), e.origin.clone()))
            }
            _ => {}
        }
    }
    seen
}

/// The invoked calls' `ToolCallCompleted` events a subscription receives until it ends.
async fn invoked_completions(events: &mut Events) -> Vec<ToolCallCompleted> {
    let mut seen = Vec::new();
    while let Ok(event) = events.recv().await {
        if let Event::ToolCallCompleted(e) = event.as_ref()
            && e.origin != ToolCallOrigin::Model
        {
            seen.push(ToolCallCompleted {
                agent: e.agent,
                tool_use: e.tool_use.clone(),
                name: e.name.clone(),
                content: e.content.clone(),
                is_error: e.is_error,
                origin: e.origin.clone(),
            });
        }
    }
    seen
}

/// Calls `echo` from its own set with its input.
struct Relay(Arc<ToolSet>);

#[async_trait]
impl DynTool for Relay {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "relay".into(),
            description: "Call echo.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        cx.invoke_tool(self.0.clone(), "echo", input).await
    }
}

#[tokio::test]
async fn a_call_two_levels_down_names_the_call_that_made_it() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let calls = Arc::new(Calls::default());
    let echo = Arc::new(ToolSet::new(vec![Arc::new(EchoTool)]).unwrap());
    let relay = Arc::new(ToolSet::new(vec![Arc::new(Relay(echo))]).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "program", json!({"tool": "relay", "input": {"text": "x"}}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop))
        .tool(Arc::new(Program(relay)))
        .layer_tool(calls.clone());
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;

    let calls = calls.0.lock().unwrap().clone();
    let (relay, echo) = (calls[1].id.clone(), calls[2].id.clone());
    let under = |parent: &str| ToolCallOrigin::Invoked { parent_call: Some(parent.into()) };
    let expected = [
        ("started", "c1".to_string(), ToolCallOrigin::Model),
        ("started", relay.clone(), under("c1")),
        ("started", echo.clone(), under(&relay)),
        ("completed", echo, under(&relay)),
        ("completed", relay, under("c1")),
        ("completed", "c1".to_string(), ToolCallOrigin::Model),
    ];
    assert_eq!(tool_calls(&mut events).await, expected);
}

/// Calls the agent's own `echo` tool, outside any model turn, and returns its result.
struct EchoFromPolicy;

#[async_trait]
impl Policy for EchoFromPolicy {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "EchoFromPolicy".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let tools = session.tools().clone();
        let result = session.cx().invoke_tool(tools, "echo", json!({"text": "own"})).await;
        let value = result.map_err(|e| Error::Failed(e.to_string()))?;
        Ok(Arc::new(Message::assistant(value.to_string())))
    }
}

#[tokio::test]
async fn a_policy_calls_the_agents_own_tools() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let calls = Arc::new(Calls::default());
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(EchoFromPolicy))
        .tool(Arc::new(EchoTool))
        .layer_tool(calls.clone());
    let reply = harness.spawn(agent).execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;
    assert_eq!(reply.text(), "echoed: own");
    let calls = calls.0.lock().unwrap().clone();
    assert_eq!((calls.len(), calls[0].name.as_str(), calls[0].depth), (1, "echo", 0));
}

#[tokio::test]
async fn a_nested_call_sees_only_the_tools_it_was_given() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let calls = Arc::new(Calls::default());
    let (agent, provider) = program(&calls, json!({"tool": "program", "input": {}}));
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;

    let requests = provider.requests();
    let result = requests[1].messages.last().unwrap().content[0].as_tool_result().unwrap();
    assert!(result.is_error);
    assert_eq!(render_text(&result.content), "unknown tool: program; the available tools are echo");
}

#[tokio::test]
async fn a_call_into_an_empty_set_says_no_tools_are_available() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let tools = Arc::new(ToolSet::new(vec![]).unwrap());
    let error = Cx::for_test(&harness).invoke_tool(tools, "echo", json!({})).await.unwrap_err();
    assert_eq!(error.to_string(), "unknown tool: echo; no tools are available");
    harness.shutdown().await;
}

/// Runs until cancelled.
struct Wait;

#[async_trait]
impl Policy for Wait {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Wait".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        session.cx().cancel_token().cancelled().await;
        Err(Error::Cancelled)
    }
}

/// Spawns a waiting sub-agent and returns.
struct SpawnWaiting(Arc<Mutex<Option<AgentId>>>);

#[async_trait]
impl DynTool for SpawnWaiting {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn".into(),
            description: "Spawn a sub-agent.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let handle = cx
            .spawn(Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(Wait)), Lifetime::Call)
            .execute();
        *self.0.lock().unwrap() = Some(handle.await?.id());
        Ok(ToolValue::text("spawned"))
    }
}

#[tokio::test]
async fn a_nested_calls_sub_agents_record_the_model_tool_use_and_end_with_the_call() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let spawned = Arc::new(Mutex::new(None));
    let tools = Arc::new(ToolSet::new(vec![Arc::new(SpawnWaiting(spawned.clone()))]).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "program", json!({"tool": "spawn", "input": {}}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(Program(tools)));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    handle.join().await.unwrap();
    harness.shutdown().await;

    let child = spawned.lock().unwrap().unwrap();
    let records = journal.records();
    let spawned_event = records
        .iter()
        .find_map(|r| match &*r.event {
            Event::AgentSpawned(s) if s.agent == child => Some(s),
            _ => None,
        })
        .unwrap();
    assert_eq!(spawned_event.tool_use.as_deref(), Some("c1"));
    let seq = |is: &dyn Fn(&Record) -> bool| records.iter().find(|r| is(r)).unwrap().seq;
    let child_finished = seq(&|r| matches!(&*r.event, Event::AgentFinished(f) if f.agent == child));
    let result_appended = seq(&|r| match &*r.event {
        Event::MessageAppended(m) => m.agent == handle.id() && m.message.role == Role::Tool,
        _ => false,
    });
    assert!(child_finished < result_appended);
}

/// Panics, fails, or waits to be cancelled, by its input.
struct Misbehave(Arc<tokio::sync::Notify>);

#[async_trait]
impl DynTool for Misbehave {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "misbehave".into(),
            description: "Misbehave.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        match input["how"].as_str() {
            Some("panic") => panic!("nested panic"),
            Some("fail") => Err(ToolError::message("nested failure")),
            _ => {
                self.0.notify_one();
                std::future::pending().await
            }
        }
    }
}

/// Calls `misbehave` and returns what the nested call did, as text.
struct Report(Arc<ToolSet>);

#[async_trait]
impl DynTool for Report {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "report".into(),
            description: "Report on a nested call.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        match cx.invoke_tool(self.0.clone(), "misbehave", input).await {
            Ok(_) => Ok(ToolValue::text("ok")),
            Err(stopped @ ToolError::Cancelled(_)) => Err(stopped),
            Err(e) => Ok(ToolValue::text(format!("nested: {e}"))),
        }
    }
}

#[tokio::test]
async fn a_nested_panic_or_error_reaches_the_calling_tool_and_not_the_history() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let tools = Arc::new(ToolSet::new(vec![Arc::new(Misbehave(Default::default()))]).unwrap());
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![
            ("c1", "report", json!({"how": "panic"})),
            ("c2", "report", json!({"how": "fail"})),
        ]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider.clone(), Arc::new(ToolLoop)).tool(Arc::new(Report(tools)));
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    harness.spawn(agent).prompt("go").execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;
    let failed: Vec<_> = invoked_completions(&mut events)
        .await
        .into_iter()
        .map(|e| (e.is_error, render_text(&e.content)))
        .collect();
    assert!(failed.contains(&(true, "nested failure".into())), "{failed:?}");
    assert!(failed.contains(&(true, "tool panicked: nested panic".into())), "{failed:?}");

    let mut results: Vec<(String, String)> = provider.requests()[1]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(Block::as_tool_result)
        .map(|r| (r.id.clone(), render_text(&r.content)))
        .collect();
    results.sort();
    assert_eq!(
        results,
        [
            ("c1".into(), "nested: tool panicked: nested panic".into()),
            ("c2".into(), "nested: nested failure".into())
        ]
    );
}

#[tokio::test]
async fn cancelling_the_agent_ends_a_nested_call() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let entered = Arc::new(tokio::sync::Notify::new());
    let tools = Arc::new(ToolSet::new(vec![Arc::new(Misbehave(entered.clone()))]).unwrap());
    let provider =
        Arc::new(ScriptedProvider::new([Step::tool_uses(vec![("c1", "report", json!({}))])]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(Report(tools)));
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified()).await.unwrap();
    handle.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), handle.join()).await;
    assert!(matches!(result.unwrap(), Err(Error::Cancelled)));
    harness.shutdown().await;
    let completed = invoked_completions(&mut events).await;
    assert_eq!(completed.len(), 1);
    assert!(completed[0].is_error);
    assert_eq!(render_text(&completed[0].content), "cancelled");
}

#[tokio::test]
async fn a_dropped_call_completes_as_cancelled_and_one_never_started_sends_nothing() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let entered = Arc::new(tokio::sync::Notify::new());
    let tools = Arc::new(ToolSet::new(vec![Arc::new(Misbehave(entered.clone()))]).unwrap());
    let cx = Cx::for_test(&harness);
    let call = cx.invoke_tool(tools.clone(), "misbehave", json!({}));
    tokio::select! {
        _ = call => panic!("the call never returns"),
        _ = entered.notified() => {}
    }
    cx.cancel(cx.agent_id()).unwrap();
    assert!(cx.invoke_tool(tools, "misbehave", json!({})).await.is_err());
    drop(cx);
    harness.shutdown().await;

    let seen = tool_calls(&mut events).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].0, "started");
    assert_eq!((seen[1].0, &seen[1].1), ("completed", &seen[0].1));
    assert_eq!(seen[1].2, ToolCallOrigin::Invoked { parent_call: None });
}

/// Never returns, and takes a while to drop.
struct SlowDrop(Arc<tokio::sync::Notify>);

struct Blocking;

impl Drop for Blocking {
    fn drop(&mut self) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[async_trait]
impl DynTool for SlowDrop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_drop".into(),
            description: "Wait, and take a while to stop.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, _cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let _blocking = Blocking;
        self.0.notify_one();
        std::future::pending().await
    }
}

/// Starts a nested call to `slow_drop` on a task of its own, and returns once it has started.
struct Background {
    tools: Arc<ToolSet>,
    entered: Arc<tokio::sync::Notify>,
    journal: Arc<MemoryJournal>,
    /// Whether the call's result had been journaled when the nested call ended, and whether
    /// the nested call was cancelled.
    ended: Arc<Mutex<Option<(bool, bool)>>>,
}

#[async_trait]
impl DynTool for Background {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "background".into(),
            description: "Call a tool in the background.".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let (tools, journal, ended) =
            (self.tools.clone(), self.journal.clone(), self.ended.clone());
        tokio::spawn(async move {
            let result = cx.invoke_tool(tools, "slow_drop", json!({})).await;
            let appended = transcript(journal.records()).iter().any(|m| m.role == Role::Tool);
            let cancelled = matches!(result, Err(ToolError::Cancelled(CancelCause::Cancelled)));
            *ended.lock().unwrap() = Some((appended, cancelled));
        });
        self.entered.notified().await;
        Ok(ToolValue::text("returned"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nested_call_left_running_ends_with_its_caller_before_the_result() {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let entered = Arc::new(tokio::sync::Notify::new());
    let tools = Arc::new(ToolSet::new(vec![Arc::new(SlowDrop(entered.clone()))]).unwrap());
    let ended = Arc::new(Mutex::new(None));
    let tool = Background { tools, entered, journal: journal.clone(), ended: ended.clone() };
    let provider = Arc::new(ScriptedProvider::new([
        Step::tool_uses(vec![("c1", "background", json!({}))]),
        Step::text("done"),
    ]));
    let agent = Agent::new(provider, Arc::new(ToolLoop)).tool(Arc::new(tool));
    let handle = harness.spawn(agent).prompt("go").execute().await.unwrap();
    let join = tokio::time::timeout(std::time::Duration::from_secs(2), handle.join());
    join.await.unwrap().unwrap();
    harness.shutdown().await;

    let (appended, cancelled) = ended.lock().unwrap().take().unwrap();
    assert!(!appended, "the result waited for the nested call");
    assert!(cancelled);
}

/// Calls `echo` itself, outside any tool call.
struct PolicyCalls(Arc<ToolSet>);

#[async_trait]
impl Policy for PolicyCalls {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "PolicyCalls".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        let content = session
            .cx()
            .invoke_tool(self.0.clone(), "echo", json!({"text": "policy"}))
            .await
            .map_err(|e| Error::Failed(e.to_string()))?;
        Ok(Arc::new(Message::new(Role::Assistant, content.into_content())))
    }
}

#[tokio::test]
async fn a_policy_can_call_a_tool_through_the_tool_chain() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let calls = Arc::new(Calls::default());
    let tools = Arc::new(ToolSet::new(vec![Arc::new(EchoTool)]).unwrap());
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PolicyCalls(tools)))
        .layer_tool(calls.clone());
    let answer = harness.spawn(agent).execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;
    assert_eq!(answer.text(), "echoed: policy");
    let calls = calls.0.lock().unwrap().clone();
    assert_eq!((calls[0].depth, calls[0].tool_use.clone()), (0, None), "made by no tool");
}

#[tokio::test]
async fn a_policys_call_has_no_parent() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let tools = Arc::new(ToolSet::new(vec![Arc::new(EchoTool)]).unwrap());
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(PolicyCalls(tools)));
    harness.spawn(agent).execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;
    let completed = invoked_completions(&mut events).await;
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].origin, ToolCallOrigin::Invoked { parent_call: None });
    assert_eq!(
        (completed[0].is_error, render_text(&completed[0].content)),
        (false, "echoed: policy".into())
    );
}

#[tokio::test]
async fn an_invoked_call_returns_once_its_sub_agents_have_finished() {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let spawned = Arc::new(Mutex::new(None));
    let tools = Arc::new(ToolSet::new(vec![Arc::new(SpawnWaiting(spawned.clone()))]).unwrap());
    let policy = common::policy(move |session| {
        let tools = tools.clone();
        let cx = session.cx().clone();
        Box::pin(async move {
            cx.invoke_tool(tools, "spawn", json!({})).await.unwrap();
            let live: Vec<AgentId> = cx.live_agents().iter().map(|agent| agent.id).collect();
            Ok(Arc::new(Message::assistant(format!("{}", live == [cx.agent_id()]))))
        })
    });
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), policy);
    let answer = harness.spawn(agent).execute().await.unwrap().join().await.unwrap();
    harness.shutdown().await;
    assert!(spawned.lock().unwrap().is_some());
    assert_eq!(answer.text(), "true");
}
