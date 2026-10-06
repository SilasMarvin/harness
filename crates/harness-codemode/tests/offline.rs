use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use async_trait::async_trait;
use base64::Engine as _;
use harness_codemode::CodeTool;
use harness_codemode::Limits;
use harness_codemode::OnlyCode;
use harness_codemode::Vm;
use harness_codemode::declarations;
use harness_core::Agent;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Harness;
use harness_core::Image;
use harness_core::Message;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Policy;
use harness_core::RuntimeConfig;
use harness_core::Tool;
use harness_core::ToolCall;
use harness_core::ToolInvoke;
use harness_core::ToolResult;
use harness_core::text_content;
use harness_core::text_of;
use harness_middleware::Approval;
use harness_middleware::Approver;
use harness_middleware::OutputValidator;
use harness_middleware::SchemaValidation;
use harness_middleware::ValidateOutput;
use harness_testing::MemoryJournal;
use harness_testing::ScriptedProvider;
use harness_testing::Step;
use serde_json::Value;
use serde_json::json;
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=";
#[derive(Default)]
struct Trace {
    calls: Mutex<Vec<Value>>,
    active: AtomicUsize,
    effects: AtomicUsize,
    slow_entered: tokio::sync::Notify,
    fatal_kinds: Mutex<Vec<&'static str>>,
}
struct Active(Arc<Trace>);
impl Active {
    fn new(trace: Arc<Trace>) -> Self {
        trace.active.fetch_add(1, Ordering::SeqCst);
        Self(trace)
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct FixtureTool {
    name: &'static str,
    trace: Arc<Trace>,
}
#[async_trait]
impl Tool for FixtureTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "Harmless local feasibility fixture"
    }
    fn schema(&self) -> Value {
        if self.name == "echo" {
            json!({"type":"object","required":["text"],"properties":{"text":{"type":"string"}},"additionalProperties":false})
        } else {
            json!({"type":"object"})
        }
    }
    fn output_schema(&self) -> Option<Value> {
        (self.name == "structured").then(|| json!({"anyOf":[{"type":"object","required":["value","tags"],"properties":{"value":{"type":"integer"},"tags":{"type":"array","items":{"type":"string"}}},"additionalProperties":false},{"type":"array","items":{"type":"integer"}}]}))
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        match self.name {
            "echo" => {
                self.trace.effects.fetch_add(1, Ordering::SeqCst);
                Ok(text_content(input["text"].as_str().unwrap_or_default()))
            }
            "hidden" => {
                self.trace.effects.fetch_add(1, Ordering::SeqCst);
                Ok(text_content("hidden executed"))
            }
            "wrapper" => cx.invoke_tool("code", input).await,
            "cancel_fail" => Err(Error::Cancelled),
            "shutdown_fail" => Err(Error::ShutDown),
            "huge_error" => Err(Error::Tool("x".repeat(100_000))),
            "journal_fail" => Err(Error::Journal("synthetic journal failure".into())),
            "deny" => Err(Error::Tool("denied tool was executed".into())),
            "fail" => Err(Error::Tool("fixture failed".into())),
            "slow" => {
                let _active = Active::new(self.trace.clone());
                self.trace.slow_entered.notify_one();
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(text_content("slow completed"))
            }
            "large" => Ok(text_content("x".repeat(100_000))),
            "image" => {
                let count = input["count"].as_u64().unwrap_or(1).min(40);
                let data = if let Some(size) = input["bytes"].as_u64() {
                    let size = (size as usize).clamp(8, 2 * 1024 * 1024 + 1);
                    base64::engine::general_purpose::STANDARD
                        .encode([b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0u8; size - 8]].concat())
                } else if input["large"] == true {
                    base64::engine::general_purpose::STANDARD
                        .encode([b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0u8; 1024]].concat())
                } else {
                    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=".into()
                };
                Ok((0..count)
                    .map(|_| {
                        Box::new(Image { media_type: "image/png".into(), data: data.clone() })
                            as Box<dyn harness_core::Block>
                    })
                    .collect())
            }
            "structured" => harness_core::json_content(if input["kind"] == "array" {
                json!([1, 2, 3])
            } else if input["kind"] == "bad" {
                json!({"value":"wrong","tags":[]})
            } else {
                json!({"value":7,"tags":["a","b"]})
            }),
            "null" => harness_core::json_content(Value::Null),
            "empty" => Ok(vec![]),
            "mixed" => {
                let mut content = harness_core::json_content(json!({"count":3}))?;
                content.push(Box::new(Image { media_type: "image/png".into(), data: PNG.into() }));
                Ok(content)
            }
            _ => Err(Error::Tool("unknown fixture".into())),
        }
    }
}
struct AliasTool(std::sync::Weak<CodeTool>);
#[async_trait]
impl Tool for AliasTool {
    fn name(&self) -> &str {
        "alias"
    }
    fn description(&self) -> &str {
        "re-entry alias fixture"
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        self.0.upgrade().unwrap().call(input, cx).await
    }
}
struct Observe(Arc<Trace>, &'static str);
#[async_trait]
impl Middleware<ToolCall> for Observe {
    async fn handle(
        &self,
        invoke: ToolInvoke,
        next: Next<ToolCall>,
    ) -> harness_core::Result<Content> {
        self.0.calls.lock().map_err(|e| Error::Tool(e.to_string()))?.push(json!({"layer":self.1,"name":invoke.name,"agent":invoke.cx.agent_id().to_string(),"call_id":invoke.id(),"parent_id":invoke.parent_id(),"cx_id":invoke.cx.tool_use_id(),"input":invoke.input}));
        tokio::time::sleep(Duration::from_millis(1)).await;
        let is_code = invoke.name == "code";
        let result = next.run(invoke).await;
        if is_code {
            let kind = match &result {
                Err(Error::Cancelled) => Some("cancelled"),
                Err(Error::ShutDown) => Some("shutdown"),
                Err(Error::Journal(_)) => Some("journal"),
                _ => None,
            };
            if let Some(kind) = kind {
                self.0.fatal_kinds.lock().unwrap().push(kind);
            }
        }
        result
    }
}
struct Gate;
#[async_trait]
impl Approver for Gate {
    async fn approve(&self, invoke: &ToolInvoke) -> std::result::Result<(), String> {
        if invoke.name == "deny" { Err("fixture approval denied".into()) } else { Ok(()) }
    }
}
struct OutputCheck;
#[async_trait]
impl OutputValidator for OutputCheck {
    async fn validate(
        &self,
        _invoke: &ToolInvoke,
        _output: &Content,
    ) -> std::result::Result<(), String> {
        Ok(())
    }
}
struct RunOnce;
#[async_trait]
impl Policy for RunOnce {
    async fn run(&self, mut session: harness_core::Session) -> harness_core::Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.call(request).await?;
        session.dispatch().await?;
        Ok(session
            .history()
            .last()
            .cloned()
            .ok_or_else(|| Error::Policy("missing results".into()))?)
    }
}
fn fixture_limits() -> Limits {
    Limits {
        fuel: 500_000_000,
        qjs_memory: 8 * 1024 * 1024,
        wasm_memory: 32 * 1024 * 1024,
        bridge_bytes: 64 * 1024,
        output_bytes: 16 * 1024,
        image_decoded_bytes: 12 * 1024,
        ..Default::default()
    }
}
struct Case {
    name: &'static str,
    source: String,
    error: bool,
    options: Value,
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_spike_fixtures() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST").map_err(|_| anyhow!("set HARNESS_CODE_GUEST to the explicitly built guest artifact; run spike/run-content.sh"))?;
    let started = Instant::now();
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(&path)?, fixture_limits())?);
    println!(
        "{}",
        json!({"kind":"module","imports":vm.imports,"compile_ms":started.elapsed().as_millis(),"wasm_bytes":std::fs::metadata(&path)?.len()})
    );
    let (_, decl_agent, _, _) =
        setup(vm.clone(), json!({"source":"return 0;"}), Arc::new(Trace::default()));
    let declarations = declarations(decl_agent.tools());
    if let Ok(dir) = std::env::var("HARNESS_SPIKE_EVIDENCE") {
        std::fs::write(
            std::path::Path::new(&dir).join("function-declarations.d.ts"),
            &declarations,
        )?;
    }
    println!(
        "{}",
        json!({"kind":"declarations","source":"native input/output schemas","text":declarations})
    );
    drop(decl_agent);
    let cases = vec![
        Case{name:"undeclared_tool",source:"try{callTool('hidden',{});}catch(e){return 'caught success';}".into(),error:true,options:json!({})},
        Case{name:"wrapper_reentry",source:"tools.wrapper({source:'return 1;'});".into(),error:true,options:json!({})},
        Case{name:"alias_reentry",source:"tools.alias({source:'return 1;'});".into(),error:true,options:json!({})},
        Case{name:"fatal_cancel",source:"try{tools.cancel_fail({});}catch(e){return 'caught success';}".into(),error:true,options:json!({})},
        Case{name:"fatal_shutdown",source:"try{tools.shutdown_fail({});}catch(e){return 'caught success';}".into(),error:true,options:json!({})},
        Case{name:"guest_diagnostic_bound",source:"throw Error('x'.repeat(100000));".into(),error:true,options:json!({"output_cap":128})},
        Case{name:"oversized_native_error",source:"tools.huge_error({});".into(),error:true,options:json!({})},
        Case{name:"image_helper_extra_fields",source:"image({...tools.image({}),extra:true});".into(),error:true,options:json!({})},
        Case{name:"fatal_journal",source:"try{tools.journal_fail({});}catch(e){return 'caught success';}".into(),error:true,options:json!({})},
        Case { name:"explicit_null",source:"return tools.null({});".into(),error:false,options:json!({}) },
        Case { name:"empty_content",source:"return tools.empty({});".into(),error:false,options:json!({}) },
        Case { name:"mixed_json_image",source:"const r=tools.mixed({}); if(!Array.isArray(r)||r[0].count!==3) throw Error('mixed shape'); image(r[1]); return r[0];".into(),error:false,options:json!({}) },
        Case { name:"image_bad_base64",source:"image({type:'image',media_type:'image/png',data:'!invalid!'});".into(),error:true,options:json!({}) },
        Case { name:"image_bad_mime",source:"const r=tools.image({}); r.media_type='image/svg+xml'; image(r);".into(),error:true,options:json!({}) },
        Case { name:"image_mime_signature_mismatch",source:"const r=tools.image({}); r.media_type='image/jpeg'; image(r);".into(),error:true,options:json!({}) },
        Case { name:"image_extra_fields",source:"const r=tools.image({}); __items.push({...r,extra:true});".into(),error:true,options:json!({}) },
        Case { name:"partial_output_discarded",source:"image(tools.image({})); text('discard'); throw Error('later failure');".into(),error:true,options:json!({}) },
        Case { name:"serial_async_middleware",source:"const a=tools.echo({text:'one'}); const b=tools.echo({text:'two'}); return [a,b];".into(),error:false,options:json!({}) },
        Case { name:"json_text_stays_text",source:"const r=tools.echo({text:'{\"value\":7}'}); if(typeof r !== 'string') throw Error('heuristic parse'); return r;".into(),error:false,options:json!({}) },
        Case { name:"structured_object",source:"const r=tools.structured({kind:'object'}); return r.value+r.tags.length;".into(),error:false,options:json!({}) },
        Case { name:"structured_array",source:"return tools.structured({kind:'array'}).reduce((a,b)=>a+b,0);".into(),error:false,options:json!({}) },
        Case { name:"output_schema_rejection",source:"return tools.structured({kind:'bad'});".into(),error:true,options:json!({}) },
        Case { name:"image_forwarding",source:"const r=tools.image({}); image(r); if(r.type!=='image' || typeof r.data!=='string') throw Error('not tagged base64'); return r.media_type;".into(),error:false,options:json!({}) },
        Case { name:"missing_tool",source:"try {callTool('missing',{});} catch(e){return e.message;}".into(),error:false,options:json!({}) },
        Case { name:"approval_rejection",source:"return tools.deny({});".into(),error:true,options:json!({}) },
        Case { name:"schema_rejection",source:"return tools.echo({text:99});".into(),error:true,options:json!({}) },
        Case { name:"tool_failure",source:"return tools.fail({});".into(),error:true,options:json!({}) },
        Case { name:"catch_tool_failure",source:"try { tools.fail({}); } catch(e) { return e.message; }".into(),error:false,options:json!({}) },
        Case { name:"no_ambient_io",source:"return [typeof process,typeof require,typeof fetch,typeof fs,typeof setTimeout];".into(),error:false,options:json!({}) },
        Case { name:"process_call_rejected",source:"return process.exec('printf unexpected');".into(),error:true,options:json!({}) },
        Case { name:"cpu_deadline",source:"while(true){}".into(),error:true,options:json!({"timeout_ms":100}) },
        Case { name:"quickjs_memory_bound",source:"return 'x'.repeat(16000000);".into(),error:true,options:json!({"qjs_memory":2*1024*1024}) },
        Case { name:"wasmtime_memory_bound",source:"return 'x'.repeat(64000000);".into(),error:true,options:json!({"qjs_memory":128*1024*1024,"wasm_memory":8*1024*1024}) },
        Case { name:"guest_output_bound",source:"return 'x'.repeat(17000);".into(),error:true,options:json!({}) },
        Case { name:"native_output_bound",source:"return tools.large({});".into(),error:true,options:json!({}) },
        Case { name:"completed_effect_survives_failure",source:"tools.echo({text:'completed'}); throw Error('later failure');".into(),error:true,options:json!({}) },
        Case { name:"host_deadline",source:"tools.slow({});".into(),error:true,options:json!({"timeout_ms":100}) },
        Case { name:"call_count_bound",source:"for(let i=0;i<33;i++) tools.echo({text:'x'});".into(),error:true,options:json!({}) },
        Case { name:"input_bound",source:" ".repeat(65537),error:true,options:json!({}) },
        Case { name:"stack_bound",source:"function f(){return f()+1;} return f();".into(),error:true,options:json!({}) },
        Case { name:"recursive_code",source:"callTool('code',{source:'return 1;'});".into(),error:true,options:json!({}) },
        Case { name:"promise_result_rejected",source:"return Promise.resolve(7);".into(),error:true,options:json!({}) },
        Case { name:"instance_writes",source:"globalThis.saved=7; return saved;".into(),error:false,options:json!({}) },
        Case { name:"fresh_instance",source:"return typeof saved;".into(),error:false,options:json!({}) },
        Case { name:"output_order",source:"text('before'); image(tools.image({})); text('after');".into(),error:false,options:json!({}) },
        Case { name:"image_requires_tag",source:"image({__handle:999});".into(),error:true,options:json!({}) },
        Case { name:"host_image_count",source:"const r=tools.image({}); for(let i=0;i<33;i++) __items.push(r);".into(),error:true,options:json!({}) },
        Case { name:"host_image_array_count",source:"for(const r of tools.image({count:33})) __items.push(r);".into(),error:true,options:json!({}) },
        Case { name:"image_output_byte_bound",source:"const r=tools.image({large:true}); for(let i=0;i<20;i++) __items.push(r);".into(),error:true,options:json!({}) },
        Case { name:"guest_output_item_envelope_bound",source:"for(let i=0;i<1025;i++) __items.push({type:'text',text:''});".into(),error:true,options:json!({}) },
    ];
    let case_count = cases.len() + 2;
    for case in cases {
        run_case(vm.clone(), case).await?;
    }
    let dir = tempfile::tempdir()?;
    let command = format!("cd '{}' && printf 'wasm-shell-ok'", dir.path().display());
    run_case(vm.clone(),Case {name:"explicit_bash",source:format!("const r=tools.bash({{command:{}}}); if(typeof r!=='string') throw Error('Bash text changed'); return JSON.parse(r);",serde_json::to_string(&command)?),error:false,options:json!({})}).await?;
    cancellation(vm.clone()).await?;
    let count = Arc::strong_count(&vm);
    ensure!(count == 1, "VM escaped a case: {count}");
    println!(
        "{}",
        json!({"kind":"complete","cases":case_count,"vm_owners":count,"host_workers":2,"max_tool_concurrency":1})
    );
    Ok(())
}
fn setup(
    vm: Arc<Vm>,
    input: Value,
    trace: Arc<Trace>,
) -> (Harness, Agent, Arc<ScriptedProvider>, Arc<MemoryJournal>) {
    let journal = MemoryJournal::new();
    let config = RuntimeConfig {
        max_tool_concurrency: std::num::NonZeroUsize::new(1).unwrap(),
        ..Default::default()
    };
    let harness = Harness::builder()
        .journal(journal.clone())
        .config(config)
        .layer_tool(Arc::new(Observe(trace.clone(), "runtime")))
        .layer_tool(Arc::new(SchemaValidation::new()))
        .layer_tool(Arc::new(Approval::new(Arc::new(Gate))))
        .layer_tool(Arc::new(ValidateOutput::new(Arc::new(OutputCheck))))
        .build();
    let provider = ScriptedProvider::new([Step::tool_call("code-1", "code", input)]);
    let mut agent = Agent::new(provider.clone(), Arc::new(RunOnce))
        .layer_model(Arc::new(OnlyCode))
        .layer_tool(Arc::new(OnlyCode))
        .layer_tool(Arc::new(Observe(trace.clone(), "agent")));
    let mut native: Vec<Arc<dyn Tool>> = vec![Arc::new(harness_tools::BashTool)];
    for name in [
        "echo",
        "deny",
        "slow",
        "fail",
        "large",
        "image",
        "structured",
        "null",
        "empty",
        "mixed",
        "wrapper",
        "alias",
        "cancel_fail",
        "journal_fail",
        "shutdown_fail",
        "huge_error",
        "missing",
    ] {
        native.push(Arc::new(FixtureTool { name, trace: trace.clone() }));
    }
    let code = Arc::new(CodeTool::new(vm, &native).unwrap());
    agent = agent.tool(code.clone());
    for tool in native {
        if tool.name() == "missing" {
            continue;
        }
        if tool.name() == "alias" {
            agent = agent.tool(Arc::new(AliasTool(Arc::downgrade(&code))));
        } else {
            agent = agent.tool(tool);
        }
    }
    agent = agent.tool(Arc::new(FixtureTool { name: "hidden", trace: trace.clone() }));
    (harness, agent, provider, journal)
}
async fn run_case(vm: Arc<Vm>, case: Case) -> Result<()> {
    let trace = Arc::new(Trace::default());
    let mut input = case.options;
    input["source"] = json!(case.source);
    let (harness, agent, provider, journal) = setup(vm, input, trace.clone());
    let started = Instant::now();
    let mut handle = harness.spawn(agent).prompt("offline code fixture").execute().await?;
    let id = handle.id().to_string();
    let message = tokio::time::timeout(Duration::from_secs(5), handle.join()).await??;
    harness.shutdown().await;
    let result = message
        .content
        .iter()
        .find_map(|b| b.as_any().downcast_ref::<ToolResult>())
        .ok_or_else(|| anyhow!("missing paired code result"))?;
    ensure!(
        result.id == "code-1" && result.is_error == case.error,
        "{}: unexpected status {}: {}",
        case.name,
        result.is_error,
        text_of(&result.content)
    );
    ensure!(
        provider.requests()[0].tools.len() == 1 && provider.requests()[0].tools[0].name == "code",
        "advertisement was not code-only"
    );
    let calls = trace.calls.lock().map_err(|e| anyhow!(e.to_string()))?;
    ensure!(
        calls.iter().all(|c| c["agent"] == id
            && c["call_id"] == c["cx_id"]
            && (c["parent_id"] == "code-1"
                || c["parent_id"].as_str().is_some_and(|id| id.starts_with("host-"))
                || (c["name"] == "code" && c["call_id"] == "code-1"))),
        "context changed"
    );
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "work leaked");
    let history = journal
        .records()
        .iter()
        .filter_map(|r| {
            r.event
                .as_any()
                .downcast_ref::<harness_core::MessageAppended>()
                .map(|e| e.message.clone())
        })
        .collect::<Vec<_>>();
    let uses = history.iter().flat_map(|m| m.tool_uses()).collect::<Vec<_>>();
    ensure!(uses.len() == 1 && uses[0].name == "code", "fabricated nested model history");
    harness_testing::check_tool_pairing(&history).map_err(|e| anyhow!("history: {e}"))?;
    let unique = calls
        .iter()
        .filter(|c| c["layer"] == "runtime")
        .map(|c| c["call_id"].to_string())
        .collect::<std::collections::HashSet<_>>();
    ensure!(
        unique.len() == calls.iter().filter(|c| c["layer"] == "runtime").count(),
        "invocation IDs reused"
    );
    let text = text_of(&harness_core::model_content(&result.content)?);
    match case.name {
        "undeclared_tool" => ensure!(text.contains("undeclared native capability")&&trace.effects.load(Ordering::SeqCst)==0&&!calls.iter().any(|call|call["name"]=="hidden"),"capability list bypassed"),
        "alias_reentry" | "wrapper_reentry" => ensure!(text.contains("recursive code entry forbidden"),"re-entry guard bypassed"),
        "fatal_cancel" | "fatal_shutdown" | "fatal_journal" => {
            ensure!(!text.contains("caught success"),"fatal error became catchable success");
            let expected = match case.name { "fatal_cancel" => "cancelled", "fatal_shutdown" => "shutdown", _ => "journal" };
            ensure!(trace.fatal_kinds.lock().unwrap().contains(&expected),"fatal error kind was lost");
        },
        "guest_diagnostic_bound" => ensure!(text.contains("diagnostic exceeds bound") && text.len()<512,"guest diagnostic escaped bound"),
        "oversized_native_error" => ensure!(text.contains("response exceeds bound") && text.len()<512,"native error was not bounded"),
        "image_helper_extra_fields" => ensure!(text.contains("image requires tagged"),"extra image fields normalized away"),
        "media_default_at_limit" => ensure!(result.content[0].as_any().downcast_ref::<Image>().is_some_and(|image|base64::engine::general_purpose::STANDARD.decode(&image.data).unwrap().len()==2*1024*1024),"default image boundary rejected"),
        "media_default_over_limit" => ensure!(text.contains("decoded bytes exceed bound"),"decoded image limit bypassed"),
        "explicit_null" => ensure!(result.content.len()==1 && result.content[0].as_any().downcast_ref::<harness_core::Json>().is_some_and(|j| j.value.is_null()), "null lost"),
        "empty_content" => ensure!(text=="[]", "empty content shape"),
        "mixed_json_image" => ensure!(result.content.len()==2 && result.content[0].as_any().is::<Image>() && result.content[1].as_any().is::<harness_core::Json>(), "mixed media lost"),
        "partial_output_discarded" => ensure!(result.content.len()==1 && !text.contains("discard"), "partial output leaked"),
        "host_image_count" | "host_image_array_count" => ensure!(text.contains("image count exceeds bound"),"host did not bound image expansion"),
        "image_output_byte_bound" => ensure!(text.contains("output exceeds bound"),"image bytes escaped the output bound"),
        "fresh_instance" => ensure!(text=="undefined","state persisted"),
        "output_order" => ensure!(result.content.len()==3 && result.content[0].as_any().is::<harness_core::Text>() && result.content[1].as_any().is::<Image>() && result.content[2].as_any().is::<harness_core::Text>(), "output reordered"),
        "cpu_deadline" | "host_deadline" => ensure!(started.elapsed()<Duration::from_millis(500) && text.contains("deadline"),"deadline did not interrupt owned work"),
        "serial_async_middleware" => ensure!(
            text == "[\"one\",\"two\"]"
                && calls.iter().filter(|c| c["name"] == "echo").count() == 4,
            "serial chain failed"
        ),
        "structured_object" => ensure!(text == "9", "structured object not usable"),
        "structured_array" => ensure!(text == "6", "structured array not usable"),
        "image_forwarding" => ensure!(
            result.content.iter().any(|b| b
                .as_any()
                .downcast_ref::<Image>()
                .is_some_and(|i| i.data == "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=")),
            "image flattened"
        ),
        "missing_tool" => ensure!(text.contains("unknown tool"), "missing lookup skipped"),
        "approval_rejection" => ensure!(
            text.contains("approval denied")
                && !calls.iter().any(|c| c["name"] == "deny" && c["layer"] == "agent"),
            "approval bypassed"
        ),
        "schema_rejection" => ensure!(
            text.contains("invalid input") && trace.effects.load(Ordering::SeqCst) == 0,
            "schema bypassed"
        ),
        "no_ambient_io" => ensure!(
            text == "[\"undefined\",\"undefined\",\"undefined\",\"undefined\",\"undefined\"]",
            "ambient I/O exists"
        ),
        "explicit_bash" => ensure!(
            text.contains("wasm-shell-ok") && text.contains("stdout") && text.contains("exit_code"),
            "Bash bridge failed"
        ),
        "bash_nonzero_application_result" => ensure!(text == "7", "Bash nonzero became tool error"),
        "completed_effect_survives_failure" => {
            ensure!(trace.effects.load(Ordering::SeqCst) == 1, "completed effect disappeared")
        }
        _ => {}
    }
    println!(
        "{}",
        json!({"case":case.name,"pass":true,"elapsed_ms":started.elapsed().as_millis(),"is_error":result.is_error,"result":text,"trace":*calls,"active_after":0,"effects":trace.effects.load(Ordering::SeqCst)})
    );
    Ok(())
}
async fn cancellation(vm: Arc<Vm>) -> Result<()> {
    let trace = Arc::new(Trace::default());
    let (harness, agent, _, _) =
        setup(vm, json!({"source":"return tools.slow({});"}), trace.clone());
    let mut handle = harness.spawn(agent).prompt("cancel fixture").execute().await?;
    tokio::time::timeout(Duration::from_secs(3), trace.slow_entered.notified()).await?;
    // This timer runs while the guest's synchronous import is suspended on a Rust await.
    let before = Instant::now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), handle.join()).await?;
    ensure!(matches!(result, Err(Error::Cancelled)), "unexpected cancel: {:?}", result.err());
    let snapshot = handle.snapshot();
    ensure!(
        snapshot.messages.last().is_some_and(|m| m.content.iter().any(|b| b
            .as_any()
            .downcast_ref::<ToolResult>()
            .is_some_and(|r| r.id == "code-1" && r.is_error))),
        "cancel did not settle outer result"
    );
    harness.shutdown().await;
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "cancel left active work");
    println!(
        "{}",
        json!({"case":"cancel_host_await","pass":true,"elapsed_ms":before.elapsed().as_millis(),"active_after":0,"outer_result_settled":true})
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cpu_loop_cancellation_keeps_a_single_worker_responsive() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(&path)?, fixture_limits())?);
    let trace = Arc::new(Trace::default());
    let (harness, agent, _, _) =
        setup(vm, json!({"source":"while(true){}","timeout_ms":2000}), trace.clone());
    let mut handle = harness.spawn(agent).prompt("CPU cancellation").execute().await?;
    let started = Instant::now();
    tokio::time::sleep(Duration::from_millis(50)).await;
    ensure!(
        started.elapsed() < Duration::from_millis(500),
        "CPU loop stalled the only Tokio worker"
    );
    ensure!(
        trace.calls.lock().unwrap().iter().any(|call| call["name"] == "code"),
        "code never entered"
    );
    handle.cancel();
    ensure!(
        matches!(
            tokio::time::timeout(Duration::from_secs(1), handle.join()).await?,
            Err(Error::Cancelled)
        ),
        "CPU cancel did not settle"
    );
    ensure!(
        handle.snapshot().messages.last().is_some_and(|m| m.content.iter().any(|block| block
            .as_any()
            .downcast_ref::<ToolResult>()
            .is_some_and(|r| r.is_error && r.id == "code-1"))),
        "CPU cancel pairing missing"
    );
    harness.shutdown().await;
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "CPU cancel leaked owned work");
    Ok(())
}

#[tokio::test]
async fn direct_native_model_calls_are_rejected_by_code_only_gate() -> Result<()> {
    let trace = Arc::new(Trace::default());
    let provider = ScriptedProvider::builder()
        .tool_call("direct", "echo", json!({"text":"should not execute"}))
        .build();
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(RunOnce))
        .layer_model(Arc::new(OnlyCode))
        .layer_tool(Arc::new(OnlyCode))
        .tool(Arc::new(FixtureTool { name: "echo", trace: trace.clone() }));
    let mut handle = harness.spawn(agent).prompt("direct native gate").execute().await?;
    let message = handle.join().await?;
    let result = message.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    ensure!(
        result.is_error && text_of(&result.content).contains("code-only dispatch"),
        "direct native call escaped gate"
    );
    ensure!(trace.effects.load(Ordering::SeqCst) == 0, "direct tool executed");
    ensure!(provider.requests()[0].tools.is_empty(), "unexpected native advertisement");
    harness.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_defaults_support_bounded_screenshot_media() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::new(&path)?);
    for (name, bytes, error) in [
        ("media_default_at_limit", 2 * 1024 * 1024, false),
        ("media_default_over_limit", 2 * 1024 * 1024 + 1, true),
    ] {
        run_case(
            vm.clone(),
            Case {
                name,
                source: format!("image(tools.image({{bytes:{bytes}}}));"),
                error,
                options: json!({}),
            },
        )
        .await?;
    }
    Ok(())
}
