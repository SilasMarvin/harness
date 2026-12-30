mod common;

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::ensure;
use async_trait::async_trait;
use common::returned;
use harness_codemode::Vm;
use harness_codemode::VmLimits;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Session;
use harness_core::ToolError;
use harness_core::ToolSet;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::event::ToolCallOrigin;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_core::render_text;
use harness_middleware::SchemaValidation;
use harness_testing::EchoTool;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Barrier;

#[derive(Default)]
struct Trace {
    calls: Mutex<Vec<Value>>,
    hits: Mutex<Vec<String>>,
    active: AtomicUsize,
}
struct Active(Arc<Trace>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}
struct Audit(Arc<Trace>, &'static str);
#[async_trait]
impl Middleware<ToolCall> for Audit {
    async fn handle(
        &self,
        req: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        self.0.calls.lock().unwrap().push(json!({
            "layer": self.1, "name": req.name, "id": req.id(), "parent": common::parent(&req),
            "agent": req.cx.agent_id().to_string(), "cx_id": req.cx.tool_use_id(),
            "selected": req.tools.get(&req.name).map(|tool| tool.spec().description)
        }));
        next.run(req).await
    }
}
/// Refuses the calls the fixture marks as denied.
struct Gate;
#[async_trait]
impl Middleware<ToolCall> for Gate {
    async fn handle(
        &self,
        req: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        if req.input["deny"] == true {
            return Err(ToolError::message("scope fixture denied"));
        }
        next.run(req).await
    }
}
struct Batch;
#[async_trait]
impl Policy for Batch {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Batch".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.step(request, NonZeroUsize::new(2).unwrap()).await?;
        let results = session
            .history()
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(Block::as_tool_result)
            .cloned()
            .collect();
        Ok(Arc::new(Message::tool_results(results)))
    }
}
struct ValueTool {
    name: &'static str,
    instance: &'static str,
    integer: bool,
    trace: Arc<Trace>,
    barrier: Option<Arc<Barrier>>,
}
#[async_trait]
impl DynTool for ValueTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: self.instance.into(),
            input_schema: json!({"type":"object","required":["value"],"additionalProperties":false,
                "properties":{"value":{"type":if self.integer {"integer"} else {"string"}},
                    "bad_output":{"type":"boolean"},"deny":{"type":"boolean"},"hold":{"type":"boolean"}}}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({"type":"object","required":["instance","value"],"additionalProperties":false,
            "properties":{"instance":{"const":self.instance},
                "value":{"type":if self.integer {"integer"} else {"string"}}}})
    }
    async fn invoke(&self, input: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        self.trace.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(self.trace.clone());
        self.trace.hits.lock().unwrap().push(self.instance.into());
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        if input["hold"] == true {
            std::future::pending::<()>().await;
        }
        let value = if input["bad_output"] == true { Value::Null } else { input["value"].clone() };
        common::json(json!({"instance":self.instance,"value":value}))
    }
}
/// A tool a script may call, which middleware renames before it runs.
struct Renamed(&'static str);
#[async_trait]
impl DynTool for Renamed {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: "renamed fixture".into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        Err(ToolError::message("a renamed call ran under its old name"))
    }
}
struct Rewrite;
#[async_trait]
impl Middleware<ToolCall> for Rewrite {
    async fn handle(
        &self,
        mut req: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        match req.name.as_str() {
            "redirect" => req.name = "lookup".into(),
            "escape" => req.name = "echo".into(),
            _ => {}
        }
        next.run(req).await
    }
}
fn vm() -> Result<Arc<Vm>> {
    Ok(Arc::new(Vm::new(VmLimits::default())?))
}
fn native(
    name: &'static str,
    instance: &'static str,
    integer: bool,
    trace: &Arc<Trace>,
    barrier: Option<Arc<Barrier>>,
) -> Arc<dyn DynTool> {
    Arc::new(ValueTool { name, instance, integer, trace: trace.clone(), barrier })
}
fn wrapper(vm: &Arc<Vm>, name: &str, tools: &[Arc<dyn DynTool>]) -> Result<Arc<dyn DynTool>> {
    Ok(Arc::new(common::code_tool(vm.clone(), tools.to_vec()).name(name).build()?))
}
fn harness(trace: &Arc<Trace>, journal: &Arc<MemoryJournal>, rewrite: bool) -> Harness {
    let mut builder =
        Harness::builder(journal.clone()).layer_tool(Arc::new(Audit(trace.clone(), "runtime")));
    if rewrite {
        builder = builder.layer_tool(Arc::new(Rewrite));
    }
    builder.layer_tool(Arc::new(SchemaValidation::new())).layer_tool(Arc::new(Gate)).build()
}
fn agent(
    provider: &Arc<ScriptedProvider>,
    trace: &Arc<Trace>,
    tools: Vec<Arc<dyn DynTool>>,
) -> Agent {
    let mut agent = Agent::new(provider.clone(), Arc::new(Batch))
        .layer_tool(Arc::new(Audit(trace.clone(), "agent")));
    for tool in tools {
        agent = agent.tool(tool);
    }
    agent
}
fn values(message: &Message) -> Result<Vec<(String, bool, Value)>> {
    message
        .content
        .iter()
        .map(|block| {
            let result = block.as_tool_result().unwrap();
            Ok((result.id.clone(), result.is_error, returned(&result.content)))
        })
        .collect()
}
async fn execute(
    trace: &Arc<Trace>,
    provider: &Arc<ScriptedProvider>,
    tools: Vec<Arc<dyn DynTool>>,
    rewrite: bool,
) -> Result<(Arc<Message>, Arc<MemoryJournal>)> {
    let journal = Arc::new(MemoryJournal::new());
    let harness = harness(trace, &journal, rewrite);
    let handle = harness.spawn(agent(provider, trace, tools)).execute().await?;
    let result = tokio::time::timeout(Duration::from_secs(5), handle.join()).await?;
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;
    let message = result?;
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "native work outlived execution");
    let calls = trace.calls.lock().unwrap();
    let ids: HashSet<_> = calls.iter().map(|call| call["id"].as_str().unwrap()).collect();
    for id in ids {
        let layers: Vec<_> = calls.iter().filter(|call| call["id"] == id).collect();
        // A nested call's context still names the model's tool use it serves.
        ensure!(
            layers.iter().all(|call| {
                let serves = if call["parent"].is_null() { &call["id"] } else { &call["parent"] };
                call["cx_id"] == *serves && call["agent"] == handle.id().to_string()
            }),
            "invocation identity lost"
        );
        if layers.len() == 2 {
            ensure!(
                layers[0]["layer"] == "runtime" && layers[1]["layer"] == "agent",
                "middleware chain reordered"
            );
        }
    }
    Ok((message, journal))
}

#[tokio::test]
async fn one_collection_drives_description_execution_and_native_ownership() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let first = native("code", "private", true, &trace, None);
    let second = native("lookup", "other", false, &trace, None);
    let weak = Arc::downgrade(&first);
    let tools: Vec<Arc<dyn DynTool>> = vec![first, second];
    let code = Arc::new(common::code_tool(vm, tools).build()?);
    ensure!(weak.upgrade().is_some(), "wrapper did not retain its native tool");
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use(
        "outer",
        "code",
        json!({"source":"const [a,b] = await Promise.all([tools.code({value:7}), tools.lookup({value:'ok'})]); return [Object.keys(tools),a.value,b.value];"}),
    )]));
    let (message, _) = execute(&trace, &provider, vec![code], false).await?;
    ensure!(
        values(&message)? == vec![("outer".into(), false, json!([["code", "lookup"], 7, "ok"]))],
        "native code name was rejected"
    );
    ensure!(
        provider.requests()[0].tools.len() == 1 && provider.requests()[0].tools[0].name == "code",
        "private tools were advertised"
    );
    let requests = provider.requests();
    let advertised = &requests[0].tools[0].description;
    ensure!(
        advertised.contains("### tools.code\nprivate\n"),
        "native code documentation was omitted"
    );
    ensure!(
        advertised.contains("### tools.lookup\nother\n") && advertised.contains("  lookup(args:"),
        "second tool is missing from the model catalog"
    );
    let members = advertised
        .lines()
        .filter(|line| {
            line.starts_with("  ") && !line.starts_with("   ") && line.contains("(args: ")
        })
        .count();
    ensure!(members == 2, "description advertises a different catalog");
    let start = advertised
        .find("  code(args: ")
        .ok_or_else(|| anyhow::anyhow!("native code declaration was omitted"))?;
    let (input, output) = advertised[start..]
        .split_once("): Promise<")
        .ok_or_else(|| anyhow::anyhow!("native code Promise result type was omitted"))?;
    let output = output.split_once(">;\n").map_or(output, |(output, _)| output);
    ensure!(input.contains("value: number"), "native code input type was omitted");
    ensure!(
        output.contains("instance: \"private\"") && output.contains("value: number"),
        "native code structured output type was omitted"
    );
    ensure!(weak.upgrade().is_none(), "native references survived wrapper teardown");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_wrappers_and_ordinary_tool_compose_with_same_name_native_schemas() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let barrier = Arc::new(Barrier::new(2));
    let a = wrapper(
        &vm,
        "data_code",
        &[native("lookup", "numbers", true, &trace, Some(barrier.clone()))],
    )?;
    let b =
        wrapper(&vm, "other_code", &[native("lookup", "strings", false, &trace, Some(barrier))])?;
    let provider = Arc::new(ScriptedProvider::new([Step::tool_uses([
        ("a", "data_code", json!({"source":"return await tools.lookup({value:42});"})),
        ("b", "other_code", json!({"source":"return await tools.lookup({value:'text'});"})),
        ("c", "echo", json!({"text":"ordinary"})),
    ])]));
    let (message, journal) =
        execute(&trace, &provider, vec![a, b, Arc::new(EchoTool)], false).await?;
    let mut actual = values(&message)?;
    actual.sort_by(|a, b| a.0.cmp(&b.0));
    ensure!(
        actual
            == vec![
                ("a".into(), false, json!({"instance":"numbers","value":42})),
                ("b".into(), false, json!({"instance":"strings","value":"text"})),
                ("c".into(), false, json!("echoed: ordinary"))
            ],
        "wrapper scopes collided: {actual:?}"
    );
    let requests = provider.requests();
    ensure!(
        requests.len() == 1
            && requests[0].tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>()
                == ["data_code", "other_code", "echo"],
        "registration did not control advertisement"
    );
    let calls = trace.calls.lock().unwrap();
    for (parent, selected) in [("a", "numbers"), ("b", "strings")] {
        let nested: Vec<_> = calls.iter().filter(|call| call["parent"] == parent).collect();
        ensure!(
            nested.len() == 2
                && nested.iter().all(|call| call["selected"] == selected
                    && call["id"].as_str().unwrap().starts_with("invoke-")),
            "scoped invocation skipped middleware"
        );
    }
    ensure!(
        harness_testing::transcript(journal.records())
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| block.as_tool_use().is_some())
            .count()
            == 3,
        "native calls fabricated model tool uses"
    );
    Ok(())
}

#[tokio::test]
async fn each_wrapper_uses_its_own_input_output_and_approval_middleware() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let a = wrapper(&vm, "a_code", &[native("lookup", "numbers", true, &trace, None)])?;
    let b = wrapper(&vm, "b_code", &[native("lookup", "strings", false, &trace, None)])?;
    let provider = Arc::new(ScriptedProvider::new([Step::tool_uses([
        (
            "a",
            "a_code",
            json!({"source":"return (await Promise.allSettled([tools.lookup({value:1}),tools.lookup({value:'wrong'}),tools.lookup({value:2,bad_output:true}),tools.lookup({value:3,deny:true})])).map(r=>r.status);"}),
        ),
        (
            "b",
            "b_code",
            json!({"source":"return (await Promise.allSettled([tools.lookup({value:'ok'}),tools.lookup({value:9}),tools.lookup({value:'bad',bad_output:true}),tools.lookup({value:'denied',deny:true})])).map(r=>r.status);"}),
        ),
    ])]));
    let (message, _) = execute(&trace, &provider, vec![a, b], false).await?;
    for (_, error, value) in values(&message)? {
        ensure!(
            !error && value == json!(["fulfilled", "rejected", "rejected", "rejected"]),
            "scoped schema/approval/output validation failed"
        );
    }
    let hits = trace.hits.lock().unwrap();
    ensure!(
        hits.len() == 4 && hits.iter().filter(|hit| *hit == "numbers").count() == 2,
        "rejected inputs or approvals executed"
    );
    Ok(())
}

#[tokio::test]
async fn middleware_renames_resolve_in_the_code_tools_own_tools() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let private = vec![
        native("lookup", "private", true, &trace, None),
        Arc::new(Renamed("redirect")) as Arc<dyn DynTool>,
        Arc::new(Renamed("escape")),
    ];
    let code = wrapper(&vm, "scoped_code", &private)?;
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use(
        "outer",
        "scoped_code",
        json!({"source":
        "const b=await tools.redirect({value:2}); const errors=await Promise.allSettled([tools.escape({text:'escape'}),callTool('echo',{text:'escape'})]); return [b.instance,...errors.map(r=>r.reason.message)];"}),
    )]));
    let (message, _) = execute(
        &trace,
        &provider,
        vec![code, Arc::new(EchoTool), native("lookup", "global", false, &trace, None)],
        true,
    )
    .await?;
    let actual = values(&message)?;
    ensure!(!actual[0].1, "scoped execution failed: {actual:?}");
    let result = actual[0].2.as_array().unwrap();
    ensure!(
        result[0] == "private"
            && result[1].as_str().unwrap().contains("unknown tool: echo")
            && result[2].as_str().unwrap().contains("unknown tool: echo"),
        "a call reached a tool outside the code tool's own: {result:?}"
    );
    ensure!(*trace.hits.lock().unwrap() == ["private"], "global shadow tool executed");
    let calls = trace.calls.lock().unwrap();
    ensure!(
        calls.iter().filter(|call| call["name"] == "echo").all(|call| call["selected"].is_null()),
        "unknown name fell back to agent registry"
    );
    Ok(())
}

#[tokio::test]
async fn a_code_tool_runs_only_when_the_model_calls_it() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let inner = wrapper(&vm, "inner_code", &[native("lookup", "inner", true, &trace, None)])?;
    let outer = wrapper(&vm, "outer_code", &[inner])?;
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use(
        "outer",
        "outer_code",
        json!({"source":"try { await tools.inner_code({source:'return 1;'}); } catch (e) { return e.message; }"}),
    )]));
    let (message, _) = execute(&trace, &provider, vec![outer], false).await?;
    let actual = values(&message)?;
    ensure!(
        actual[0].2.as_str().is_some_and(|text| text
            .contains("`inner_code` is a code tool, which runs only when the model calls it")),
        "a code tool ran inside another's program: {actual:?}"
    );
    ensure!(trace.hits.lock().unwrap().is_empty(), "the inner program ran");
    Ok(())
}

/// Runs a program of the code tool it holds, without a model.
struct RunsProgram(Arc<ToolSet>, &'static str);
#[async_trait]
impl Policy for RunsProgram {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RunsProgram".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let input = json!({ "source": self.1 });
        let ran = session.cx().invoke_tool(self.0.clone(), "outer_code", input).await;
        let content = ran.map_err(|e| Error::Failed(e.to_string()))?.into_content();
        Ok(Arc::new(Message::new(harness_core::Role::Assistant, content)))
    }
}

#[tokio::test]
async fn a_code_tool_never_runs_from_a_program_a_policy_started() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let inner = wrapper(&vm, "inner_code", &[native("lookup", "inner", true, &trace, None)])?;
    let outer = Arc::new(ToolSet::new(vec![wrapper(&vm, "outer_code", &[inner])?])?);
    let program = "try { return await tools.inner_code({source:'await tools.lookup({value:1}); \
                   return 1;'}); } catch (e) { return e.message; }";
    let runs = Arc::new(RunsProgram(outer, program));
    let harness = harness(&trace, &Arc::new(MemoryJournal::new()), false);
    let handle = harness.spawn(Agent::new(Arc::new(ScriptedProvider::new([])), runs));
    let message = handle.execute().await?.join().await?;
    harness.shutdown().await;
    ensure!(
        common::body(&message.content)
            .contains("`inner_code` is a code tool, which runs only when the model calls it"),
        "a code tool ran inside another's program: {:?}",
        message.content
    );
    ensure!(trace.hits.lock().unwrap().is_empty(), "the inner program ran");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_two_wrapper_invocations_settles_both_scopes() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let barrier = Arc::new(Barrier::new(3));
    let a = wrapper(
        &vm,
        "a_code",
        &[native("lookup", "numbers", true, &trace, Some(barrier.clone()))],
    )?;
    let b = wrapper(
        &vm,
        "b_code",
        &[native("lookup", "strings", false, &trace, Some(barrier.clone()))],
    )?;
    let provider = Arc::new(ScriptedProvider::new([Step::tool_uses([
        ("a", "a_code", json!({"source":"return await tools.lookup({value:1,hold:true});"})),
        ("b", "b_code", json!({"source":"return await tools.lookup({value:'x',hold:true});"})),
    ])]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = harness(&trace, &journal, false);
    let handle = harness.spawn(agent(&provider, &trace, vec![a, b])).execute().await?;
    tokio::time::timeout(Duration::from_secs(2), barrier.wait()).await?;
    ensure!(trace.active.load(Ordering::SeqCst) == 2, "both scoped native calls did not start");
    handle.cancel();
    ensure!(
        matches!(
            tokio::time::timeout(Duration::from_secs(2), handle.join()).await?,
            Err(Error::Cancelled)
        ),
        "cancelled batch did not settle"
    );
    ensure!(
        trace.active.load(Ordering::SeqCst) == 0,
        "scoped native work survived batch settlement"
    );
    let results = harness_testing::transcript(journal.records())
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(Block::as_tool_result)
        .map(|result| (result.id.clone(), result.is_error))
        .collect::<Vec<_>>();
    ensure!(
        results == [("a".into(), true), ("b".into(), true)],
        "cancelled results were not durably paired"
    );
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribers_see_each_program_call_under_the_code_call() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let barrier = Arc::new(Barrier::new(3));
    let tools = vec![
        native("lookup", "numbers", true, &trace, Some(barrier.clone())),
        native("other", "strings", false, &trace, Some(barrier)),
    ];
    let code = Arc::new(common::code_tool(vm, tools).build()?);
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use(
        "outer",
        "code",
        json!({"source":"tools.lookup({value:3,hold:true}); const [a,b] = await Promise.all([tools.lookup({value:1}), tools.other({value:'s'})]); return [a.value,b.value];"}),
    )]));
    let journal = Arc::new(MemoryJournal::new());
    let harness = harness(&trace, &journal, false);
    let mut events = harness.subscribe(NonZeroUsize::new(1024).unwrap());
    let handle = harness.spawn(agent(&provider, &trace, vec![code])).execute().await?;
    let message = tokio::time::timeout(Duration::from_secs(5), handle.join()).await??;
    let result = message.content[0].as_tool_result().unwrap();
    let shown = common::shown(&result.content);
    ensure!(shown.contains("Output:\n[1,\"s\"]"), "the program failed: {shown}");
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;

    let invoked = ToolCallOrigin::Invoked { parent_call: Some("outer".into()) };
    let (mut started, mut completed) = (Vec::new(), Vec::new());
    while let Ok(event) = events.recv().await {
        match event.as_ref() {
            Event::ToolCallStarted(e) if e.origin == invoked => started.push(e.tool_use.clone()),
            Event::ToolCallCompleted(e) if e.origin == invoked => {
                completed.push((e.tool_use.clone(), e.is_error, render_text(&e.content)))
            }
            Event::ToolCallCompleted(e) => {
                ensure!(e.tool_use == "outer" && completed.len() == 3, "the code call ended first")
            }
            _ => {}
        }
    }
    ensure!(started.len() == 3, "started: {started:?}");
    let mut ids: Vec<_> = completed.iter().map(|(id, ..)| id.clone()).collect();
    ids.sort();
    started.sort();
    ensure!(ids == started, "each call completes once: {completed:?}");
    let cancelled = completed.iter().filter(|(_, error, text)| *error && text == "cancelled");
    ensure!(cancelled.count() == 1, "the call left running completes cancelled: {completed:?}");
    Ok(())
}

#[test]
fn construction_rejects_duplicate_capabilities_and_invalid_wrapper_names() -> Result<()> {
    let vm = vm()?;
    let tool: Arc<dyn DynTool> = Arc::new(EchoTool);
    let error = common::code_tool(vm.clone(), vec![tool.clone(), tool]).build().err().unwrap();
    ensure!(
        error.to_string() == "invalid tools: two tools are named `echo`",
        "duplicate capabilities: {error}"
    );
    ensure!(
        common::code_tool(vm.clone(), vec![]).name("").build().is_err(),
        "empty wrapper name accepted"
    );
    ensure!(
        common::code_tool(vm, vec![]).name("x".repeat(129)).build().is_err(),
        "oversized wrapper name accepted"
    );
    Ok(())
}

/// Runs a program with the code tool it holds, as a policy can, and answers with the result.
struct RunsCode(Arc<harness_core::ToolSet>);

#[async_trait]
impl Policy for RunsCode {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RunsCode".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let source = json!({"source": "return await tools.echo({text: 'from a policy'});"});
        let value = session
            .cx()
            .invoke_tool(self.0.clone(), "code", source)
            .await
            .map_err(|e| Error::Failed(e.to_string()))?;
        Ok(Arc::new(Message::new(harness_core::Role::Assistant, value.into_content())))
    }
}

#[tokio::test]
async fn a_policy_can_run_a_code_tool() -> Result<()> {
    let code = harness_codemode::CodeTool::builder(vm()?).tool(Arc::new(EchoTool)).build()?;
    let tools = Arc::new(harness_core::ToolSet::new(vec![Arc::new(code)]).unwrap());
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(RunsCode(tools)));
    let answer = harness.spawn(agent).execute().await?.join().await?;
    harness.shutdown().await;
    ensure!(answer.text().ends_with("echoed: from a policy"), "{}", answer.text());
    Ok(())
}
