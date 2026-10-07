use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::ensure;
use async_trait::async_trait;
use harness_codemode::CodeTool;
use harness_codemode::Vm;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Policy;
use harness_core::RuntimeConfig;
use harness_core::Session;
use harness_core::Tool;
use harness_core::ToolCall;
use harness_core::ToolInvoke;
use harness_core::ToolResult;
use harness_middleware::Approval;
use harness_middleware::Approver;
use harness_middleware::OutputValidator;
use harness_middleware::SchemaValidation;
use harness_middleware::ValidateOutput;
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
struct Marker;
struct Audit(Arc<Trace>, &'static str);
#[async_trait]
impl Middleware<ToolCall> for Audit {
    async fn handle(
        &self,
        mut invoke: ToolInvoke,
        next: Next<ToolCall>,
    ) -> harness_core::Result<Content> {
        if invoke.parent_id().is_none() {
            invoke.cx = invoke.cx.with_invocation_extension(Marker);
        } else if invoke.cx.invocation_extension::<Marker>().is_none() {
            return Err(Error::Tool("outer invocation extension lost".into()));
        }
        self.0.calls.lock().unwrap().push(json!({
            "layer": self.1, "name": invoke.name, "id": invoke.id(), "parent": invoke.parent_id(),
            "agent": invoke.cx.agent_id().to_string(), "cx_id": invoke.cx.tool_use_id(),
            "selected": invoke.tools.get(&invoke.name).map(|tool| tool.description().to_owned())
        }));
        next.run(invoke).await
    }
}
struct Check;
#[async_trait]
impl OutputValidator for Check {
    async fn validate(&self, _: &ToolInvoke, _: &Content) -> std::result::Result<(), String> {
        Ok(())
    }
}
struct Gate;
#[async_trait]
impl Approver for Gate {
    async fn approve(&self, invoke: &ToolInvoke) -> std::result::Result<(), String> {
        if invoke.input["deny"] == true { Err("scope fixture denied".into()) } else { Ok(()) }
    }
}
struct Batch;
#[async_trait]
impl Policy for Batch {
    async fn run(&self, mut session: Session) -> harness_core::Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.step(request).await?;
        let results = session
            .history()
            .iter()
            .flat_map(|m| &m.content)
            .filter(|block| block.as_any().is::<ToolResult>())
            .map(|block| block.clone_box())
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
impl Tool for ValueTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        self.instance
    }
    fn schema(&self) -> Value {
        json!({"type":"object","required":["value"],"additionalProperties":false,
            "properties":{"value":{"type":if self.integer {"integer"} else {"string"}},
                "bad_output":{"type":"boolean"},"deny":{"type":"boolean"},"hold":{"type":"boolean"}}})
    }
    fn output_schema(&self) -> Option<Value> {
        Some(json!({"type":"object","required":["instance","value"],"additionalProperties":false,
            "properties":{"instance":{"const":self.instance},
                "value":{"type":if self.integer {"integer"} else {"string"}}}}))
    }
    async fn call(&self, input: Value, _: Cx) -> harness_core::Result<Content> {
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
        harness_core::json_content(json!({"instance":self.instance,"value":value}))
    }
}
struct Delegate {
    name: &'static str,
    target: &'static str,
}
#[async_trait]
impl Tool for Delegate {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "delegate fixture"
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        cx.invoke_tool(self.target, input).await
    }
}
struct Rewrite;
#[async_trait]
impl Middleware<ToolCall> for Rewrite {
    async fn handle(
        &self,
        mut invoke: ToolInvoke,
        next: Next<ToolCall>,
    ) -> harness_core::Result<Content> {
        match invoke.name.as_str() {
            "redirect" => invoke.name = "lookup".into(),
            "escape" => invoke.name = "echo".into(),
            _ => {}
        }
        next.run(invoke).await
    }
}
fn vm() -> Result<Arc<Vm>> {
    Ok(Arc::new(Vm::from_bytes(&std::fs::read(std::env::var("HARNESS_CODE_GUEST")?)?)?))
}
fn native(
    name: &'static str,
    instance: &'static str,
    integer: bool,
    trace: &Arc<Trace>,
    barrier: Option<Arc<Barrier>>,
) -> Arc<dyn Tool> {
    Arc::new(ValueTool { name, instance, integer, trace: trace.clone(), barrier })
}
fn wrapper(vm: &Arc<Vm>, name: &str, tools: &[Arc<dyn Tool>]) -> Result<Arc<dyn Tool>> {
    Ok(Arc::new(CodeTool::new(vm.clone(), tools.to_vec())?.with_name(name)?))
}
fn harness(trace: &Arc<Trace>, journal: &Arc<MemoryJournal>, rewrite: bool) -> Harness {
    let mut builder = Harness::builder()
        .journal(journal.clone())
        .config(RuntimeConfig {
            max_tool_concurrency: std::num::NonZeroUsize::new(2).unwrap(),
            ..Default::default()
        })
        .layer_tool(Arc::new(Audit(trace.clone(), "runtime")));
    if rewrite {
        builder = builder.layer_tool(Arc::new(Rewrite));
    }
    builder
        .layer_tool(Arc::new(SchemaValidation::new()))
        .layer_tool(Arc::new(Approval::new(Arc::new(Gate))))
        .layer_tool(Arc::new(ValidateOutput::new(Arc::new(Check))))
        .build()
}
fn agent(provider: &Arc<ScriptedProvider>, trace: &Arc<Trace>, tools: Vec<Arc<dyn Tool>>) -> Agent {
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
            let result = block.as_any().downcast_ref::<ToolResult>().unwrap();
            Ok((
                result.id.clone(),
                result.is_error,
                harness_core::programmatic_value(&result.content)?,
            ))
        })
        .collect()
}
async fn execute(
    trace: &Arc<Trace>,
    provider: &Arc<ScriptedProvider>,
    tools: Vec<Arc<dyn Tool>>,
    rewrite: bool,
) -> Result<(Arc<Message>, Arc<MemoryJournal>)> {
    let journal = MemoryJournal::new();
    let harness = harness(trace, &journal, rewrite);
    let mut handle = harness.spawn(agent(provider, trace, tools)).execute().await?;
    let result = tokio::time::timeout(Duration::from_secs(5), handle.join()).await?;
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;
    let message = result?;
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "native work outlived execution");
    let calls = trace.calls.lock().unwrap();
    let ids: HashSet<_> = calls.iter().map(|call| call["id"].as_str().unwrap()).collect();
    for id in ids {
        let layers: Vec<_> = calls.iter().filter(|call| call["id"] == id).collect();
        ensure!(
            layers
                .iter()
                .all(|call| call["cx_id"] == id && call["agent"] == handle.id().to_string()),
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
    let tools: Vec<Arc<dyn Tool>> = vec![first, second];
    let code = Arc::new(CodeTool::new(vm, tools)?);
    ensure!(weak.upgrade().is_some(), "wrapper did not retain its native tool");
    let provider = ScriptedProvider::new([Step::tool_call(
        "outer",
        "code",
        json!({"source":"const [a,b] = await Promise.all([tools.code({value:7}), tools.lookup({value:'ok'})]); return [Object.keys(tools),a.value,b.value];"}),
    )]);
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
    ensure!(advertised.contains("/** private */"), "native code documentation was omitted");
    ensure!(
        advertised.contains("/** other */") && advertised.contains("\"lookup\"(args:"),
        "second tool is missing from the model catalog"
    );
    ensure!(
        advertised.lines().filter(|line| line.trim_start().starts_with('"')).count() == 2,
        "description advertises a different catalog"
    );
    let signature = advertised
        .lines()
        .find(|line| line.trim_start().starts_with("\"code\"(args: "))
        .ok_or_else(|| anyhow::anyhow!("native code declaration was omitted"))?;
    let (input, output) = signature
        .split_once("): Promise<")
        .ok_or_else(|| anyhow::anyhow!("native code Promise result type was omitted"))?;
    ensure!(input.contains("\"value\": number"), "native code input type was omitted");
    ensure!(
        output.contains("\"instance\": \"private\"") && output.contains("\"value\": number"),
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
    let provider = ScriptedProvider::new([Step::tool_calls([
        ("a", "data_code", json!({"source":"return await tools.lookup({value:42});"})),
        ("b", "other_code", json!({"source":"return await tools.lookup({value:'text'});"})),
        ("c", "echo", json!({"text":"ordinary"})),
    ])]);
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
                    && call["id"].as_str().unwrap().starts_with("host-")),
            "scoped invocation skipped middleware"
        );
    }
    ensure!(
        harness_core::project(journal.records())
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| block.as_any().is::<harness_core::ToolUse>())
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
    let provider = ScriptedProvider::new([Step::tool_calls([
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
    ])]);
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
async fn delegation_and_middleware_rewrites_keep_scope_without_global_fallback() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let private = vec![
        native("lookup", "private", true, &trace, None),
        Arc::new(Delegate { name: "delegate", target: "lookup" }) as Arc<dyn Tool>,
        Arc::new(Delegate { name: "outside", target: "echo" }),
        Arc::new(Delegate { name: "redirect", target: "unused" }),
        Arc::new(Delegate { name: "escape", target: "unused" }),
    ];
    let code = wrapper(&vm, "scoped_code", &private)?;
    let provider = ScriptedProvider::new([Step::tool_call(
        "outer",
        "scoped_code",
        json!({"source":
        "const a=await tools.delegate({value:1}); const b=await tools.redirect({value:2}); const errors=await Promise.allSettled([tools.outside({text:'escape'}),tools.escape({text:'escape'}),callTool('echo',{text:'escape'})]); return [a.instance,b.instance,...errors.map(r=>r.reason.message)];"}),
    )]);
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
            && result[1] == "private"
            && result[2].as_str().unwrap().contains("unknown tool: echo")
            && result[3].as_str().unwrap().contains("unknown tool: echo")
            && result[4].as_str().unwrap().contains("Undeclared native capability"),
        "scope escaped: {result:?}"
    );
    ensure!(*trace.hits.lock().unwrap() == ["private", "private"], "global shadow tool executed");
    let calls = trace.calls.lock().unwrap();
    ensure!(
        calls.iter().any(|call| call["name"] == "lookup"
            && call["parent"].as_str().is_some_and(|id| id.starts_with("host-"))
            && call["selected"] == "private"),
        "native-to-native invocation lost scope"
    );
    ensure!(
        calls.iter().filter(|call| call["name"] == "echo").all(|call| call["selected"].is_null()),
        "unknown name fell back to agent registry"
    );
    Ok(())
}

#[tokio::test]
async fn named_wrapper_recursion_is_rejected_by_invocation_guard() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let inner = wrapper(&vm, "arbitrary_name", &[])?;
    let outer = wrapper(&vm, "outer_code", &[inner])?;
    let provider = ScriptedProvider::new([Step::tool_call(
        "outer",
        "outer_code",
        json!({"source":"return await tools.arbitrary_name({source:'return 1;'});"}),
    )]);
    let (message, _) = execute(&trace, &provider, vec![outer], false).await?;
    let actual = values(&message)?;
    ensure!(
        actual[0].1 && actual[0].2.as_str().unwrap().contains("recursive code entry forbidden"),
        "named wrapper bypassed recursion guard"
    );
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
    let provider = ScriptedProvider::new([Step::tool_calls([
        ("a", "a_code", json!({"source":"return await tools.lookup({value:1,hold:true});"})),
        ("b", "b_code", json!({"source":"return await tools.lookup({value:'x',hold:true});"})),
    ])]);
    let journal = MemoryJournal::new();
    let harness = harness(&trace, &journal, false);
    let mut handle = harness.spawn(agent(&provider, &trace, vec![a, b])).execute().await?;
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
    let results = harness_core::project(journal.records())
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| block.as_any().downcast_ref::<ToolResult>())
        .map(|result| (result.id.clone(), result.is_error))
        .collect::<Vec<_>>();
    ensure!(
        results == [("a".into(), true), ("b".into(), true)],
        "cancelled results were not durably paired"
    );
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;
    Ok(())
}

#[test]
fn construction_rejects_duplicate_capabilities_and_invalid_wrapper_names() -> Result<()> {
    let vm = vm()?;
    let tool: Arc<dyn Tool> = Arc::new(EchoTool);
    ensure!(
        CodeTool::new(vm.clone(), vec![tool.clone(), tool]).is_err(),
        "duplicate capabilities accepted"
    );
    ensure!(
        CodeTool::new(vm.clone(), vec![])?.with_name("").is_err(),
        "empty wrapper name accepted"
    );
    ensure!(
        CodeTool::new(vm, vec![])?.with_name("x".repeat(129)).is_err(),
        "oversized wrapper name accepted"
    );
    Ok(())
}
