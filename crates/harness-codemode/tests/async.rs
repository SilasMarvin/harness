mod common;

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
use harness_core::Content;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Session;
use harness_core::ToolError;
use harness_core::ToolResult;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_middleware::SchemaValidation;
use harness_policies::OnMaxTokens;
use harness_policies::Turns;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Barrier;
use tokio::sync::Notify;

#[derive(Default)]
struct Trace {
    active: AtomicUsize,
    peak: AtomicUsize,
    calls: Mutex<Vec<Value>>,
    completed: Mutex<Vec<String>>,
    started: Mutex<Vec<String>>,
    children: Mutex<Vec<String>>,
    child_started: Notify,
}
struct Active(Arc<Trace>);
impl Active {
    fn new(trace: Arc<Trace>) -> Self {
        let active = trace.active.fetch_add(1, Ordering::SeqCst) + 1;
        trace.peak.fetch_max(active, Ordering::SeqCst);
        Self(trace)
    }
}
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
        call: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        self.0.calls.lock().unwrap().push(json!({"layer":self.1,"name":call.name,"id":call.id(),"parent":common::parent(&call),"agent":call.cx.agent_id().to_string(),"cx_id":call.cx.tool_use_id(),"input":call.input}));
        next.run(call).await
    }
}
/// Refuses the calls the fixture marks as denied.
struct Gate;
#[async_trait]
impl Middleware<ToolCall> for Gate {
    async fn handle(
        &self,
        call: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        if call.name == "deny" {
            return Err(ToolError::message("fixture denied"));
        }
        next.run(call).await
    }
}
struct Once;
#[async_trait]
impl Policy for Once {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Once".into()
    }

    async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.call(request).await?;
        session.dispatch(NonZeroUsize::MIN).await?;
        Ok(session.history().last().unwrap().clone())
    }
}
fn vm() -> Result<Arc<Vm>> {
    let limits = VmLimits {
        max_qjs_memory: 8 * 1024 * 1024,
        max_wasm_memory: 32 * 1024 * 1024,
        max_bridge_bytes: 64 * 1024,
        max_in_flight_bytes: 128 * 1024,
        max_output_bytes: 16 * 1024,
        max_image_decoded_bytes: 12 * 1024,
        ..Default::default()
    };
    Ok(Arc::new(Vm::new(limits)?))
}
fn setup(
    vm: Arc<Vm>,
    source: &str,
    tools: Vec<Arc<dyn DynTool>>,
    trace: Arc<Trace>,
) -> (Harness, Agent, Arc<MemoryJournal>, Arc<ScriptedProvider>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone())
        .layer_tool(Arc::new(Audit(trace.clone(), "runtime")))
        .layer_tool(Arc::new(SchemaValidation::new()))
        .layer_tool(Arc::new(Gate))
        .build();
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use(
        "async-code",
        "code",
        json!({"source":source}),
    )]));
    let code = Arc::new(common::code_tool(vm, tools).build().unwrap());
    let agent = Agent::new(provider.clone(), Arc::new(Once))
        .layer_tool(Arc::new(Audit(trace, "agent")))
        .tool(code);
    (harness, agent, journal, provider)
}
async fn execute(
    vm: Arc<Vm>,
    source: &str,
    tools: Vec<Arc<dyn DynTool>>,
    trace: Arc<Trace>,
) -> Result<(Content, bool)> {
    let (harness, agent, journal, provider) = setup(vm, source, tools, trace.clone());
    let handle = harness.spawn(agent).execute().await?;
    let parent = handle.id();
    let message = tokio::time::timeout(Duration::from_secs(5), handle.join()).await??;
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;
    let result = message.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    ensure!(
        provider.requests().len() == 1
            && provider.requests()[0].tools.len() == 1
            && provider.requests()[0].tools[0].name == "code",
        "not one real code request"
    );
    let calls = trace.calls.lock().unwrap();
    for call in calls.iter().filter(|c| c["name"] != "code") {
        ensure!(
            call["parent"] == "async-code"
                && call["agent"] == parent.to_string()
                && call["cx_id"] == "async-code",
            "original Cx or parent lost"
        );
        let matching = calls.iter().filter(|c| c["id"] == call["id"]).collect::<Vec<_>>();
        let rejected_before_agent = call["name"] == "deny" || call["input"]["label"].is_number();
        ensure!(
            matching.len() == if rejected_before_agent { 1 } else { 2 },
            "unexpected middleware rejection path"
        );
        if !rejected_before_agent {
            ensure!(
                matching.iter().any(|c| c["layer"] == "runtime")
                    && matching.iter().any(|c| c["layer"] == "agent"),
                "full middleware chain skipped"
            );
        }
    }
    let parents = journal.events_of(parent);
    let history = parents
        .iter()
        .filter_map(|e| match e.as_ref() {
            Event::MessageAppended(e) => Some(e.message.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    ensure!(
        history.iter().flat_map(|m| m.tool_uses()).count() == 1,
        "fabricated native model pairs"
    );
    harness_testing::check_tool_pairing(&history).map_err(anyhow::Error::msg)?;
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "tool work survived execution");
    Ok((harness_core::clone_content(&result.content), result.is_error))
}

struct Local {
    name: &'static str,
    trace: Arc<Trace>,
    barrier: Arc<Barrier>,
    second: Arc<Notify>,
}
#[async_trait]
impl DynTool for Local {
    fn spec(&self) -> ToolSpec {
        let schema = if matches!(self.name, "hold" | "big" | "wait_child" | "nap") {
            json!({"type":"object"})
        } else {
            json!({"type":"object","required":["label"],"properties":{"label":{"type":"string","description":"Which result this caller owns."}},"additionalProperties":false})
        };
        ToolSpec {
            name: self.name.into(),
            description: "Harmless fixture; rendezvous requires two concurrent callers.".into(),
            input_schema: schema,
        }
    }
    fn output_schema(&self) -> Value {
        if matches!(self.name, "rendezvous" | "fast" | "bad_output") {
            json!({"type":"object","required":["label"],"properties":{"label":{"type":"string"}},"additionalProperties":false})
        } else {
            json!({})
        }
    }
    async fn invoke(&self, input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        if cx.tool_use_id() != Some("async-code") {
            return Err(ToolError::message("native Cx lost the model's tool use"));
        }
        let _active = Active::new(self.trace.clone());
        match self.name {
            "rendezvous" => {
                self.barrier.wait().await;
                let label = input["label"].as_str().unwrap();
                if label == "one" {
                    self.second.notified().await;
                }
                self.trace.completed.lock().unwrap().push(label.into());
                if label == "two" {
                    self.second.notify_one();
                }
                common::json(json!({"label":label}))
            }
            "hold" => {
                std::future::pending::<()>().await;
                unreachable!()
            }
            "big" => common::json("x".repeat(70000)),
            "nap" => {
                let label = input["label"].as_str().unwrap_or_default();
                self.trace.started.lock().unwrap().push(label.into());
                tokio::time::sleep(Duration::from_millis(20)).await;
                common::json(&input["label"])
            }
            "bad_output" => common::json(json!({"label":7})),
            "wait_child" => {
                self.trace.child_started.notified().await;
                Ok(ToolValue::text("child started"))
            }
            "deny" => Err(ToolError::message("denied capability executed")),
            _ => common::json(json!({"label":input["label"]})),
        }
    }
}
fn local(names: &[&'static str], trace: Arc<Trace>) -> Vec<Arc<dyn DynTool>> {
    let barrier = Arc::new(Barrier::new(2));
    let second = Arc::new(Notify::new());
    names
        .iter()
        .map(|name| {
            Arc::new(Local {
                name,
                trace: trace.clone(),
                barrier: barrier.clone(),
                second: second.clone(),
            }) as Arc<dyn DynTool>
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_native_overlap_out_of_order_completion_and_async_contract() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let tools = local(&["rendezvous"], trace.clone());
    let (content,error)=execute(vm.clone(),"return (await Promise.all([tools.rendezvous({label:'one'}),tools.rendezvous({label:'two'})])).map(r=>r.label);",tools,trace.clone()).await?;
    ensure!(
        !error && returned(&content) == json!(["one", "two"]),
        "Promise.all result mapping failed"
    );
    ensure!(
        trace.peak.load(Ordering::SeqCst) == 2
            && *trace.completed.lock().unwrap() == vec!["two", "one"],
        "barrier did not prove overlap and reverse replies"
    );
    for source in [
        "return await tools.fast({label:'chain'}).then(r=>r.label);",
        "return (await Promise.allSettled([tools.fast({label:'ok'}),tools.deny({label:'x'}),tools.bad_output({label:'x'}),tools.fast({label:7})])).map(r=>r.status);",
    ] {
        let trace = Arc::new(Trace::default());
        let (content, error) = execute(
            vm.clone(),
            source,
            local(&["fast", "deny", "bad_output"], trace.clone()),
            trace,
        )
        .await?;
        ensure!(!error, "a rejected call failed the program");
        let value = returned(&content);
        ensure!(
            value == json!("chain")
                || value == json!(["fulfilled", "rejected", "rejected", "rejected"]),
            "chaining/allSettled failed"
        );
    }
    Ok(())
}

struct ChildModel(Arc<Trace>, Option<Arc<Barrier>>);
#[async_trait]
impl Middleware<ModelCall> for ChildModel {
    async fn handle(
        &self,
        req: ModelCallReq,
        next: Next<ModelCall>,
    ) -> harness_core::Result<Outcome> {
        let _active = Active::new(self.0.clone());
        self.0.children.lock().unwrap().push(req.cx.agent_id().to_string());
        if let Some(barrier) = &self.1 {
            barrier.wait().await;
            next.run(req).await
        } else {
            self.0.child_started.notify_one();
            std::future::pending::<harness_core::Result<Outcome>>().await
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_task_subagents_overlap_and_floating_task_is_cancelled_and_settled() -> Result<()> {
    let vm = vm()?;
    let trace = Arc::new(Trace::default());
    let child = Agent::new(
        Arc::new(ScriptedProvider::new([Step::text("child done"), Step::text("child done")])),
        Arc::new(harness_policies::Chat::new(turns())),
    )
    .layer_model(Arc::new(ChildModel(trace.clone(), Some(Arc::new(Barrier::new(2))))));
    let task: Arc<dyn DynTool> =
        Arc::new(harness_tools::TaskTool::new("task", "Run a child agent.", child));
    let (content, error) = execute(
        vm.clone(),
        "return (await Promise.all([tools.task({prompt:'first'}),tools.task({prompt:'second'})])).map(r=>r.reply);",
        vec![task],
        trace.clone(),
    )
    .await?;
    ensure!(
        !error && returned(&content) == json!(["child done", "child done"]),
        "TaskTool Promise.all failed"
    );
    {
        let children = trace.children.lock().unwrap();
        ensure!(
            trace.peak.load(Ordering::SeqCst) == 2
                && children.len() == 2
                && children[0] != children[1],
            "actual child agents did not overlap"
        );
    }

    let trace = Arc::new(Trace::default());
    let child = Agent::new(
        Arc::new(ScriptedProvider::new([])),
        Arc::new(harness_policies::Chat::new(turns())),
    )
    .layer_model(Arc::new(ChildModel(trace.clone(), None)));
    let mut tools = local(&["wait_child"], trace.clone());
    tools.push(Arc::new(harness_tools::TaskTool::new("task", "Run a child agent.", child)));
    let (content, error) = execute(
        vm,
        "tools.task({prompt:'hold'}); await tools.wait_child({}); return 'settled';",
        tools,
        trace.clone(),
    )
    .await?;
    ensure!(
        !error && harness_core::render_text(&content).contains("cancelled 1 unfinished tool calls"),
        "floating call was implicitly awaited or silently discarded"
    );
    ensure!(
        trace.children.lock().unwrap().len() == 1 && trace.active.load(Ordering::SeqCst) == 0,
        "floating child did not settle"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_beyond_the_pending_bounds_wait_and_other_bounds_refuse() -> Result<()> {
    let vm = vm()?;
    let twelve: Vec<String> = (0..12).map(|i| format!("n{i}")).collect();
    for (source, expected, peak, order) in [
        (
            "return (await Promise.all(Array.from({length:12},(_,i)=>tools.nap({label:'n'+i})))).join();",
            json!(twelve.join(",")),
            8,
            twelve.clone(),
        ),
        (
            "const p='x'.repeat(50000); return (await Promise.all([1,2,3].map(i=>tools.nap({label:'p'+i,payload:p})))).join();",
            json!("p1,p2,p3"),
            2,
            vec!["p1".into(), "p2".into(), "p3".into()],
        ),
        // `small` fits beside `big` but waits behind `large`, which fits beside neither, so each
        // runs alone.
        (
            "return (await Promise.all([tools.nap({label:'big',payload:'x'.repeat(70000)}),tools.nap({label:'large',payload:'x'.repeat(131030)}),tools.nap({label:'small'})])).join();",
            json!("big,large,small"),
            1,
            vec!["big".into(), "large".into(), "small".into()],
        ),
        (
            "try{await tools.nap({payload:'x'.repeat(140000)});}catch(e){return [e.message,e.tool];}",
            json!(["the tool call's arguments exceed the limit of 131072 bytes", "nap"]),
            0,
            vec![],
        ),
        (
            "const all=[]; for(let i=0;i<32;i++) all.push(tools.nap({})); try{await tools.nap({});}catch(e){await Promise.all(all); return e.message;}",
            json!("this program has made as many tool calls as it may (32)"),
            8,
            vec![String::new(); 32],
        ),
        // A lone surrogate is not valid JSON, which a call that would wait is refused for too.
        (
            "const all=Array.from({length:8},(_,i)=>tools.nap({label:'n'+i})); try{await tools.nap({label:'\\ud800'});}catch(e){await Promise.all(all); return e.message;}",
            json!("the tool arguments are not valid JSON"),
            8,
            twelve[..8].to_vec(),
        ),
    ] {
        let trace = Arc::new(Trace::default());
        let (content, error) =
            execute(vm.clone(), source, local(&["nap"], trace.clone()), trace.clone()).await?;
        ensure!(!error && returned(&content) == expected, "{source}: {content:?}");
        ensure!(
            trace.peak.load(Ordering::SeqCst) == peak,
            "{source}: the calls in flight did not stay within the bounds"
        );
        // Calls started together reach the tool in either order, but the first `peak` to start
        // are the first made, and calls that run one at a time start in the order made.
        let started = trace.started.lock().unwrap().clone();
        let first = |calls: &[String]| {
            let mut first = calls[..peak.min(calls.len())].to_vec();
            first.sort();
            first
        };
        ensure!(
            started.len() == order.len()
                && first(&started) == first(&order)
                && (peak != 1 || started == order),
            "{source}: calls started out of order: {started:?}"
        );
    }
    let trace = Arc::new(Trace::default());
    let (content, error) = execute(
        vm.clone(),
        "for(let i=0;i<10;i++) tools.hold({}); await Promise.resolve(); return 1;",
        local(&["hold"], trace.clone()),
        trace,
    )
    .await?;
    ensure!(
        !error
            && common::body(&content).ends_with(
                "Code mode: cancelled 8 unfinished tool calls and discarded 0 unread results. 2 \
                 tool calls waiting to start never ran."
            ),
        "calls waiting to start were not reported: {}",
        common::body(&content)
    );
    let trace = Arc::new(Trace::default());
    let (content, error) = execute(
        vm.clone(),
        "try{await tools.big({});}catch(e){return e.message;}",
        local(&["big"], trace.clone()),
        trace,
    )
    .await?;
    ensure!(
        !error && harness_core::render_text(&content).contains("exceeds the bridge limit"),
        "a result larger than the bridge reached the script"
    );
    let trace = Arc::new(Trace::default());
    let (_, error) = execute(
        vm,
        "for(let i=0;i<33;i++) await tools.fast({label:'x'});",
        local(&["fast"], trace.clone()),
        trace,
    )
    .await?;
    ensure!(error, "total call bound escaped");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_fills_its_output_still_reports_the_calls_it_left_running() -> Result<()> {
    let vm = Vm::new(VmLimits { max_blocks: 4, max_images: 4, ..Default::default() })?;
    let trace = Arc::new(Trace::default());
    let (content, error) = execute(
        Arc::new(vm),
        "tools.hold({}); await Promise.resolve(); for (let i = 0; i < 4; i++) text('x');",
        local(&["hold"], trace.clone()),
        trace,
    )
    .await?;
    let text = common::body(&content);
    ensure!(!error && text.matches("<==\nx").count() == 4, "the full output was not kept: {text}");
    ensure!(
        text.ends_with(
            "\nCode mode: cancelled 1 unfinished tool calls and discarded 0 unread results."
        ),
        "the notice is missing or miscounted: {text}"
    );
    Ok(())
}

#[tokio::test]
async fn sub_agents_of_a_programs_tool_calls_finish_before_the_code_result() -> Result<()> {
    struct WaitForCancel;
    #[async_trait]
    impl Policy for WaitForCancel {
        fn name(&self) -> std::borrow::Cow<'static, str> {
            "WaitForCancel".into()
        }

        async fn run(&self, session: &mut Session) -> harness_core::Result<Arc<Message>> {
            session.cx().cancel_token().cancelled().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            Err(Error::Cancelled)
        }
    }
    struct SpawnAndReturn {
        child: Agent,
        spawned: Mutex<Option<harness_core::AgentId>>,
    }
    #[async_trait]
    impl DynTool for SpawnAndReturn {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "spawn_and_return".into(),
                description: "Spawn a sub-agent and return without joining it.".into(),
                input_schema: json!({"type":"object"}),
            }
        }
        fn output_schema(&self) -> Value {
            json!({})
        }
        async fn invoke(&self, _: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
            let child = cx.spawn(self.child.clone(), Lifetime::Call).execute().await?;
            *self.spawned.lock().unwrap() = Some(child.id());
            Ok(ToolValue::text("spawned"))
        }
    }

    let vm = vm()?;
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone()).build();
    let child = Agent::new(Arc::new(ScriptedProvider::new([])), Arc::new(WaitForCancel));
    let tool = Arc::new(SpawnAndReturn { child, spawned: Mutex::new(None) });
    let code = common::code_tool(vm, vec![tool.clone()]).build()?;
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new([Step::tool_use(
            "spawning",
            "code",
            json!({"source":"return await tools.spawn_and_return({});"}),
        )])),
        Arc::new(Once),
    )
    .tool(Arc::new(code));
    let handle = harness.spawn(agent).execute().await?;
    tokio::time::timeout(Duration::from_secs(5), handle.join()).await??;
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;

    let child = tool.spawned.lock().unwrap().expect("spawned");
    let records = journal.records();
    let seq = |found: &dyn Fn(&harness_core::Record) -> bool| {
        records.iter().find(|r| found(r)).map(|r| r.seq).expect("recorded")
    };
    let child_finished = seq(&|r| matches!(&*r.event, Event::AgentFinished(f) if f.agent == child));
    let code_result = seq(&|r| match &*r.event {
        Event::MessageAppended(m) => {
            m.agent == handle.id() && m.message.role == harness_core::Role::Tool
        }
        _ => false,
    });
    ensure!(child_finished < code_result, "the sub-agent outlived the code tool's call");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_call_progresses_while_the_program_computes() -> Result<()> {
    struct Nap(Arc<Mutex<Option<std::time::Instant>>>);
    #[async_trait]
    impl DynTool for Nap {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "nap".into(),
                description: "Sleep briefly.".into(),
                input_schema: json!({"type":"object"}),
            }
        }
        fn output_schema(&self) -> Value {
            json!({})
        }
        async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
            tokio::time::sleep(Duration::from_millis(50)).await;
            *self.0.lock().unwrap() = Some(std::time::Instant::now());
            Ok(ToolValue::text("rested"))
        }
    }

    let finished = Arc::new(Mutex::new(None));
    let code = common::code_tool(vm()?, vec![Arc::new(Nap(finished.clone()))]).build()?;
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let started = std::time::Instant::now();
    let source =
        "const nap=tools.nap({}); const t=Date.now(); while(Date.now()-t<300){} return await nap;";
    let content = code.invoke(json!({"source": source}), Cx::for_test(&harness)).await?;
    harness.shutdown().await;
    ensure!(returned(&content) == json!("rested"), "unexpected result");
    let finished = finished.lock().unwrap().expect("the tool ran") - started;
    ensure!(
        finished < Duration::from_millis(250),
        "the call waited for the program to await it: finished after {finished:?}"
    );
    Ok(())
}

fn turns() -> Turns {
    Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: None,
        max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
    }
}
