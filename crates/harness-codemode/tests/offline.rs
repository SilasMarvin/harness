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
use harness_codemode::Vm;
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
        "Harmless local fixture"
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
            "wrapper" => cx.invoke_tool("alias", input).await,
            "missing" => cx.invoke_tool("absent", input).await,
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
struct AliasTool(Arc<Mutex<std::sync::Weak<CodeTool>>>);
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
        let code = self.0.lock().unwrap().upgrade().unwrap();
        code.call(input, cx).await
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
async fn offline_runtime_fixtures() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST").map_err(|_| {
        anyhow!(
            "set HARNESS_CODE_GUEST to the guest built by mise run build-guest, or run mise test"
        )
    })?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(&path)?, fixture_limits())?);
    let mut cases = vec![
        Case{name:"undeclared_tool",source:"await callTool('hidden',{});".into(),error:true,options:json!({})},
        Case{name:"wrapper_reentry",source:"await tools.wrapper({source:'return 1;'});".into(),error:true,options:json!({})},
        Case{name:"alias_reentry",source:"await tools.alias({source:'return 1;'});".into(),error:true,options:json!({})},
        Case{name:"fatal_cancel",source:"try{await tools.cancel_fail({});}catch(e){return 'caught success';}".into(),error:true,options:json!({})},
        Case{name:"fatal_shutdown",source:"try{await tools.shutdown_fail({});}catch(e){return 'caught success';}".into(),error:true,options:json!({})},
        Case{name:"guest_diagnostic_bound",source:"throw Error('x'.repeat(100000));".into(),error:true,options:json!({"output_cap":128})},
        Case{name:"oversized_native_error",source:"await tools.huge_error({});".into(),error:true,options:json!({})},
        Case{name:"image_helper_extra_fields",source:"image({...tools.image({}),extra:true});".into(),error:true,options:json!({})},
        Case{name:"fatal_journal",source:"try{await tools.journal_fail({});}catch(e){return 'caught success';}".into(),error:true,options:json!({})},
        Case { name:"explicit_null",source:"return await tools.null({});".into(),error:false,options:json!({}) },
        Case { name:"empty_content",source:"return await tools.empty({});".into(),error:false,options:json!({}) },
        Case { name:"mixed_json_image",source:"const r=await tools.mixed({}); if(!Array.isArray(r)||r[0].count!==3) throw Error('mixed shape'); image(r[1]); return r[0];".into(),error:false,options:json!({}) },
        Case { name:"image_bad_base64",source:"image({type:'image',media_type:'image/png',data:'!invalid!'});".into(),error:true,options:json!({}) },
        Case { name:"image_bad_mime",source:"const r=await tools.image({}); r.media_type='image/svg+xml'; image(r);".into(),error:true,options:json!({}) },
        Case { name:"image_mime_signature_mismatch",source:"const r=await tools.image({}); r.media_type='image/jpeg'; image(r);".into(),error:true,options:json!({}) },
        Case { name:"image_extra_fields",source:"const r=await tools.image({}); image({...r,extra:true});".into(),error:true,options:json!({}) },
        Case { name:"partial_output_discarded",source:"image(await tools.image({})); text('discard'); throw Error('later failure');".into(),error:true,options:json!({}) },
        Case { name:"serial_await_middleware",source:"const a=await tools.echo({text:'one'}); const b=await tools.echo({text:'two'}); return [a,b];".into(),error:false,options:json!({}) },
        Case { name:"json_text_stays_text",source:"const r=await tools.echo({text:'{\"value\":7}'}); if(typeof r !== 'string') throw Error('heuristic parse'); return r;".into(),error:false,options:json!({}) },
        Case { name:"structured_object",source:"const r=await tools.structured({kind:'object'}); return r.value+r.tags.length;".into(),error:false,options:json!({}) },
        Case { name:"structured_array",source:"return (await tools.structured({kind:'array'})).reduce((a,b)=>a+b,0);".into(),error:false,options:json!({}) },
        Case { name:"output_schema_rejection",source:"return await tools.structured({kind:'bad'});".into(),error:true,options:json!({}) },
        Case { name:"image_forwarding",source:"const r=await tools.image({}); image(r); if(r.type!=='image' || typeof r.data!=='string') throw Error('not tagged base64'); return r.media_type;".into(),error:false,options:json!({}) },
        Case { name:"missing_tool",source:"try {await callTool('missing',{});} catch(e){return e.message;}".into(),error:false,options:json!({}) },
        Case { name:"approval_rejection",source:"return await tools.deny({});".into(),error:true,options:json!({}) },
        Case { name:"schema_rejection",source:"return await tools.echo({text:99});".into(),error:true,options:json!({}) },
        Case { name:"tool_failure",source:"return await tools.fail({});".into(),error:true,options:json!({}) },
        Case { name:"catch_tool_failure",source:"try { await tools.fail({}); } catch(e) { return e.message; }".into(),error:false,options:json!({}) },
        Case { name:"no_ambient_io",source:"return [typeof process,typeof require,typeof fetch,typeof fs,typeof setTimeout];".into(),error:false,options:json!({}) },
        Case { name:"process_call_rejected",source:"return process.exec('printf unexpected');".into(),error:true,options:json!({}) },
        Case { name:"cpu_deadline",source:"while(true){}".into(),error:true,options:json!({"timeout_ms":100}) },
        Case { name:"quickjs_memory_bound",source:"return 'x'.repeat(16000000);".into(),error:true,options:json!({"qjs_memory":2*1024*1024}) },
        Case { name:"per_call_limit_raise_rejected",source:"return 'x'.repeat(64000000);".into(),error:true,options:json!({"qjs_memory":128*1024*1024,"wasm_memory":8*1024*1024}) },
        Case { name:"guest_output_bound",source:"return 'x'.repeat(17000);".into(),error:true,options:json!({}) },
        Case { name:"native_output_bound",source:"return await tools.large({});".into(),error:true,options:json!({}) },
        Case { name:"completed_effect_survives_failure",source:"await tools.echo({text:'completed'}); throw Error('later failure');".into(),error:true,options:json!({}) },
        Case { name:"host_deadline",source:"await tools.slow({});".into(),error:true,options:json!({"timeout_ms":100}) },
        Case { name:"call_count_bound",source:"for(let i=0;i<33;i++) await tools.echo({text:'x'});".into(),error:true,options:json!({}) },
        Case { name:"input_bound",source:" ".repeat(65537),error:true,options:json!({}) },
        Case { name:"stack_bound",source:"function f(){return f()+1;} return f();".into(),error:true,options:json!({}) },
        Case { name:"recursive_code",source:"await callTool('code',{source:'return 1;'});".into(),error:true,options:json!({}) },
        Case { name:"promise_resolve",source:"return Promise.resolve(7);".into(),error:false,options:json!({}) },
        Case { name:"instance_writes",source:"globalThis.saved=7; return saved;".into(),error:false,options:json!({}) },
        Case { name:"fresh_instance",source:"return typeof saved;".into(),error:false,options:json!({}) },
        Case { name:"output_order",source:"text('before'); image(await tools.image({})); text('after');".into(),error:false,options:json!({}) },
        Case { name:"image_requires_tag",source:"image({__handle:999});".into(),error:true,options:json!({}) },
        Case { name:"host_image_count",source:"const r=await tools.image({}); for(let i=0;i<33;i++) image(r);".into(),error:true,options:json!({}) },
        Case { name:"host_image_array_count",source:"for(const r of await tools.image({count:33})) image(r);".into(),error:true,options:json!({}) },
        Case { name:"image_output_byte_bound",source:"const r=await tools.image({large:true}); for(let i=0;i<20;i++) image(r);".into(),error:true,options:json!({}) },
        Case { name:"guest_output_item_envelope_bound",source:"for(let i=0;i<1025;i++) text('');".into(),error:true,options:json!({}) },
    ];
    cases.extend([
        Case{name:"fatal_cancel_all_settled",source:"return await Promise.allSettled([tools.cancel_fail({})]);".into(),error:true,options:json!({})},
        Case{name:"fatal_shutdown_all_settled",source:"return await Promise.allSettled([tools.shutdown_fail({})]);".into(),error:true,options:json!({})},
        Case{name:"fatal_journal_all_settled",source:"return await Promise.allSettled([tools.journal_fail({})]);".into(),error:true,options:json!({})},
        Case{name:"private_helper_state",source:"return [typeof __native,typeof __items,typeof start,typeof pending];".into(),error:false,options:json!({})},
        Case{name:"helper_intrinsic_isolation",source:"try{JSON.stringify=()=>'{\"items\":[]}';}catch{} try{Array.prototype.toJSON=()=>[];}catch{} try{Promise.prototype.then=()=>null;}catch{} text('kept'); return await tools.structured({kind:'object'});".into(),error:false,options:json!({})},
        Case{name:"text_promise_rejected",source:"text(Promise.resolve(3));".into(),error:true,options:json!({})},
        Case{name:"stalled_promise",source:"await new Promise(()=>{});".into(),error:true,options:json!({})},
        Case{name:"microtask_loop_bound",source:"await new Promise(()=>{const tick=()=>Promise.resolve().then(tick);tick();});".into(),error:true,options:json!({"timeout_ms":100})},
        Case{name:"floating_continuation_discarded",source:"Promise.resolve().then(()=>text('lost continuation')); return 3;".into(),error:false,options:json!({})},
        Case{name:"getter_continuation_discarded",source:"return {get value(){Promise.resolve().then(()=>text('getter continuation'));return 3;}};".into(),error:false,options:json!({})},
        Case{name:"unhandled_rejection",source:"Promise.reject(Error('floating rejection')); return 3;".into(),error:true,options:json!({})},
    ]);
    for case in cases {
        run_case(vm.clone(), case).await?;
    }
    let dir = tempfile::tempdir()?;
    let command = format!("cd '{}' && printf 'wasm-shell-ok'", dir.path().display());
    run_case(vm.clone(),Case {name:"explicit_bash",source:format!("const r=await tools.bash({{command:{}}}); if(typeof r!=='string') throw Error('Bash text changed'); return JSON.parse(r);",serde_json::to_string(&command)?),error:false,options:json!({})}).await?;
    cancellation(vm.clone()).await?;
    let count = Arc::strong_count(&vm);
    ensure!(count == 1, "VM escaped a case: {count}");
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
    let alias = Arc::new(Mutex::new(std::sync::Weak::new()));
    let mut native: Vec<Arc<dyn Tool>> =
        vec![Arc::new(harness_tools::BashTool), Arc::new(AliasTool(alias.clone()))];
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
        "cancel_fail",
        "journal_fail",
        "shutdown_fail",
        "huge_error",
        "missing",
    ] {
        native.push(Arc::new(FixtureTool { name, trace: trace.clone() }));
    }
    let code = Arc::new(CodeTool::new(vm, native).unwrap());
    *alias.lock().unwrap() = Arc::downgrade(&code);
    let agent = Agent::new(provider.clone(), Arc::new(RunOnce))
        .layer_tool(Arc::new(Observe(trace, "agent")))
        .tool(code);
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
    let joined = tokio::time::timeout(Duration::from_secs(5), handle.join()).await?;
    harness.shutdown().await;
    let expected_fatal = match case.name {
        "fatal_shutdown" | "fatal_shutdown_all_settled" => Some("shutdown"),
        "fatal_journal" | "fatal_journal_all_settled" => Some("journal"),
        _ => None,
    };
    let message = match joined {
        Ok(message) => {
            ensure!(expected_fatal.is_none(), "fatal native error became agent success");
            message
        }
        Err(error) => {
            ensure!(
                matches!(
                    (&error, expected_fatal),
                    (Error::ShutDown, Some("shutdown")) | (Error::Journal(_), Some("journal"))
                ),
                "{}: unexpected agent failure {error}",
                case.name
            );
            ensure!(provider.calls() == 1, "fatal dispatch continued sampling");
            let snapshot = handle.snapshot();
            snapshot
                .messages
                .last()
                .cloned()
                .ok_or_else(|| anyhow!("missing durable fatal result"))?
        }
    };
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
        "getter_snapshot" | "to_json_snapshot" => ensure!(text == "{\"value\":1}", "returned value was serialized more than once: {text}"),
        "nested_then_getter_snapshot" => ensure!(text == "{\"nested\":{\"then\":1}}", "Promise validation reread a JSON getter: {text}"),
        "text_then_getter_snapshot" => ensure!(text == "{\"then\":1}", "text validation reread a JSON getter: {text}"),
        "argument_then_getter_snapshot" => ensure!(text == "1", "argument validation reread a JSON getter: {text}"),
        "image_getter_snapshot" => ensure!(result.content.len() == 2 && result.content[0].as_any().is::<Image>() && result.content[1].as_any().downcast_ref::<harness_core::Json>().is_some_and(|value| value.value == json!({"type":1,"media":1,"data":1})), "image fields were evaluated more than once"),
        "unawaited_promise_value" => ensure!(text.contains("Await Promise"), "Promise was emitted or passed as an empty object: {text}"),
        "undeclared_tool" => ensure!(text.to_ascii_lowercase().contains("undeclared native capability")&&trace.effects.load(Ordering::SeqCst)==0&&!calls.iter().any(|call|call["name"]=="hidden"),"capability list bypassed"),
        "alias_reentry" | "wrapper_reentry" => ensure!(text.contains("recursive code entry forbidden"),"re-entry guard bypassed"),
        "fatal_cancel" | "fatal_shutdown" | "fatal_journal" | "fatal_cancel_all_settled" | "fatal_shutdown_all_settled" | "fatal_journal_all_settled" => {
            ensure!(!text.contains("caught success"),"fatal error became catchable success");
            let expected = match case.name { "fatal_cancel" | "fatal_cancel_all_settled" => "cancelled", "fatal_shutdown" | "fatal_shutdown_all_settled" => "shutdown", _ => "journal" };
            ensure!(trace.fatal_kinds.lock().unwrap().contains(&expected),"fatal error kind was lost");
        },
        "guest_diagnostic_bound" => ensure!(text.contains("diagnostic exceeds bound") && text.len()<512,"guest diagnostic escaped bound"),
        "oversized_native_error" => ensure!(text.contains("bound") && text.len()<512,"native error was not bounded"),
        "image_helper_extra_fields" => ensure!(text.to_ascii_lowercase().contains("image requires tagged"),"extra image fields normalized away"),
        "media_default_at_limit" => ensure!(result.content[0].as_any().downcast_ref::<Image>().is_some_and(|image|base64::engine::general_purpose::STANDARD.decode(&image.data).unwrap().len()==2*1024*1024),"default image boundary rejected"),
        "media_default_over_limit" => ensure!(text.contains("decoded bytes exceed bound"),"decoded image limit bypassed"),
        "explicit_null" => ensure!(result.content.len()==1 && result.content[0].as_any().downcast_ref::<harness_core::Json>().is_some_and(|j| j.value.is_null()), "null lost"),
        "empty_content" => ensure!(text=="[]", "empty content shape"),
        "mixed_json_image" => ensure!(result.content.len()==2 && result.content[0].as_any().is::<Image>() && result.content[1].as_any().is::<harness_core::Json>(), "mixed media lost"),
        "partial_output_discarded" => ensure!(result.content.len()==1 && !text.contains("discard"), "partial output leaked"),
        "host_image_count" | "host_image_array_count" => ensure!(text.to_ascii_lowercase().contains("image count exceeds bound"),"host did not bound image expansion"),
        "image_output_byte_bound" => ensure!(text.contains("output exceeds bound"),"image bytes escaped the output bound"),
        "private_helper_state" => ensure!(text=="[\"undefined\",\"undefined\",\"undefined\",\"undefined\"]","helper state leaked"),
        "helper_intrinsic_isolation" => ensure!(result.content.len()==2 && text.contains("kept") && result.content[1].as_any().is::<harness_core::Json>(),"intrinsic mutation corrupted canonical output"),
        "text_promise_rejected" => ensure!(text.contains("Await Promise"),"Promise silently emitted as empty object"),
        "stalled_promise" => ensure!(text.contains("cannot settle") && started.elapsed()<Duration::from_millis(500),"stalled Promise was not diagnosed"),
        "microtask_loop_bound" => ensure!(started.elapsed()<Duration::from_millis(500),"microtasks stalled runtime"),
        "floating_continuation_discarded" => ensure!(!text.contains("lost continuation") && text.contains("discarded queued Promise continuations"),"floating continuation ran or disappeared silently"),
        "getter_continuation_discarded" => ensure!(!text.contains("getter continuation") && text.contains("discarded queued Promise continuations"), "getter-created queued work disappeared silently"),
        "getter_late_rejection" | "to_json_late_rejection" => {
            ensure!(text.contains("Unhandled Promise rejection") && text.contains(if case.name=="getter_late_rejection" {"late getter rejection"} else {"late toJSON rejection"}), "late serialization rejection disappeared or getters were reserialized");
        }
        "getter_late_tool_rejection" | "to_json_late_tool_rejection" => {
            ensure!(text.contains("Unhandled Promise rejection") && text.contains("Execution already settled") && trace.effects.load(Ordering::SeqCst)==0 && !calls.iter().any(|call|call["name"]=="echo"), "late tool admission rejection disappeared or a native call started");
        }
        "getter_late_rejection_overflow" | "to_json_late_rejection_overflow" => {
            ensure!(text.contains("Unhandled Promise rejection count exceeds bound"), "late rejection tracker overflow became success");
        }
        "handled_getter_rejection_no_flush" | "handled_to_json_rejection_no_flush" => {
            ensure!(text.contains("discarded queued Promise continuations") && !text.contains("ran late catch") && result.content[0].as_any().downcast_ref::<harness_core::Json>().is_some_and(|value|value.value==json!({"value":1})), "handled late rejection flushed jobs or reserialized getters");
        }
        "unhandled_rejection" => ensure!(text.contains("Unhandled Promise rejection") && text.contains("floating rejection"),"unhandled rejection became success"),
        "fresh_instance" => ensure!(text=="undefined","state persisted"),
        "output_order" => ensure!(result.content.len()==3 && result.content[0].as_any().is::<harness_core::Text>() && result.content[1].as_any().is::<Image>() && result.content[2].as_any().is::<harness_core::Text>(), "output reordered"),
        "cpu_deadline" | "host_deadline" => ensure!(started.elapsed()<Duration::from_millis(500) && text.contains("deadline"),"deadline did not interrupt owned work"),
        "serial_await_middleware" => ensure!(
            text == "[\"one\",\"two\"]"
                && calls.iter().filter(|c| c["name"] == "echo").count() == 4,
            "serial chain failed"
        ),
        "wasm_linear_memory_execution" => ensure!(!calls.is_empty() && !text.contains("invalid input") && trace.effects.load(Ordering::SeqCst)==0, "linear memory fixture was rejected before execution"),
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
    Ok(())
}
async fn cancellation(vm: Arc<Vm>) -> Result<()> {
    let trace = Arc::new(Trace::default());
    let (harness, agent, _, _) =
        setup(vm, json!({"source":"return await tools.slow({});"}), trace.clone());
    let mut handle = harness.spawn(agent).prompt("cancel fixture").execute().await?;
    tokio::time::timeout(Duration::from_secs(3), trace.slow_entered.notified()).await?;
    // The guest scheduler waits for a completion while the Rust invocation is suspended.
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
async fn unregistered_native_model_calls_fail_lookup() -> Result<()> {
    let trace = Arc::new(Trace::default());
    let provider = ScriptedProvider::builder()
        .tool_call("direct", "echo", json!({"text":"should not execute"}))
        .build();
    let harness = Harness::builder().build();
    let agent = Agent::new(provider.clone(), Arc::new(RunOnce));
    let mut handle = harness.spawn(agent).prompt("direct native gate").execute().await?;
    let message = handle.join().await?;
    let result = message.content[0].as_any().downcast_ref::<ToolResult>().unwrap();
    ensure!(
        result.is_error && text_of(&result.content).contains("unknown tool: echo"),
        "unregistered tool did not fail lookup"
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
                source: format!("image(await tools.image({{bytes:{bytes}}}));"),
                error,
                options: json!({}),
            },
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn wasm_linear_memory_limit_is_enforced_during_guest_execution() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let limits = Limits { qjs_memory: 128 * 1024 * 1024, ..fixture_limits() };
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, limits)?);
    run_case(
        vm,
        Case {
            name: "wasm_linear_memory_execution",
            source: "return 'x'.repeat(64000000);".into(),
            error: true,
            options: json!({"wasm_memory": 8 * 1024 * 1024}),
        },
    )
    .await
}

#[tokio::test]
async fn runtime_shutdown_during_host_await_settles_owned_work_with_shutdown_cause() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, fixture_limits())?);
    let trace = Arc::new(Trace::default());
    let (harness, agent, _, _) =
        setup(vm, json!({"source":"return await tools.slow({});"}), trace.clone());
    let mut handle = harness.spawn(agent).prompt("shutdown fixture").execute().await?;
    tokio::time::timeout(Duration::from_secs(3), trace.slow_entered.notified()).await?;
    tokio::time::timeout(Duration::from_secs(2), harness.shutdown()).await?;
    ensure!(
        matches!(
            tokio::time::timeout(Duration::from_secs(1), handle.join()).await?,
            Err(Error::ShutDown)
        ),
        "runtime shutdown lost its cause"
    );
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "shutdown left host work running");

    let snapshot = handle.snapshot();
    harness_testing::check_tool_pairing(&snapshot.messages).map_err(anyhow::Error::msg)?;
    ensure!(
        snapshot.messages.last().is_some_and(|message| message.content.iter().any(|block| block
            .as_any()
            .downcast_ref::<ToolResult>()
            .is_some_and(|result| result.id == "code-1"
                && result.is_error
                && text_of(&result.content).contains("interrupted")))),
        "shutdown did not append an interrupted outer result"
    );
    Ok(())
}

#[tokio::test]
async fn final_serialization_rechecks_rejections_and_overflow_without_running_late_jobs()
-> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, fixture_limits())?);
    for case in [
        Case { name:"getter_late_rejection",source:"return {get value(){Promise.reject(Error('late getter rejection'));return 3;}};".into(),error:true,options:json!({}) },
        Case { name:"getter_late_tool_rejection",source:"return {get value(){tools.echo({text:'must not execute'});return 3;}};".into(),error:true,options:json!({}) },
        Case { name:"to_json_late_rejection",source:"let reads=0;return {toJSON(){if(++reads>2)throw Error('extra serialization');Promise.reject(Error('late toJSON rejection'));return 3;}};".into(),error:true,options:json!({}) },
        Case { name:"to_json_late_tool_rejection",source:"return {toJSON(){tools.echo({text:'must not execute'});return 3;}};".into(),error:true,options:json!({}) },
        Case { name:"getter_late_rejection_overflow",source:"return {get value(){for(let i=0;i<129;i++)Promise.reject(Error('late rejection'));return 3;}};".into(),error:true,options:json!({}) },
        Case { name:"to_json_late_rejection_overflow",source:"return {toJSON(){for(let i=0;i<129;i++)Promise.reject(Error('late rejection'));return 3;}};".into(),error:true,options:json!({}) },
        Case { name:"handled_getter_rejection_no_flush",source:"let reads=0;return {get value(){if(++reads>2)throw Error('extra serialization');Promise.reject(Error('handled late rejection')).catch(()=>text('ran late catch'));return reads;}};".into(),error:false,options:json!({}) },
        Case { name:"handled_to_json_rejection_no_flush",source:"let reads=0;return {toJSON(){if(++reads>2)throw Error('extra serialization');Promise.reject(Error('handled late rejection')).catch(()=>text('ran late catch'));return {value:reads};}};".into(),error:false,options:json!({}) },
    ] {
        run_case(vm.clone(), case).await?;
    }
    Ok(())
}

#[tokio::test]
async fn returned_json_snapshots_getters_and_to_json_once() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, fixture_limits())?);
    for (name, source) in [
        (
            "getter_snapshot",
            "let reads=0; return {get value(){return ++reads===1 ? 1 : Promise.resolve(2);}};",
        ),
        (
            "to_json_snapshot",
            "let reads=0; return {toJSON(){if(++reads>1)throw Error('serialized twice');return {value:reads};}};",
        ),
        (
            "nested_then_getter_snapshot",
            "let reads=0;return {nested:{get then(){if(++reads>1)throw Error('then getter read twice');return reads;}}};",
        ),
        (
            "text_then_getter_snapshot",
            "let reads=0;text({get then(){if(++reads>1)throw Error('then getter read twice');return reads;}});",
        ),
        (
            "argument_then_getter_snapshot",
            "let reads=0;await tools.structured({get then(){if(++reads>1)throw Error('then getter read twice');return reads;}});return reads;",
        ),
        (
            "image_getter_snapshot",
            "const item=await tools.image({});const reads={type:0,media:0,data:0};image({get type(){if(++reads.type>1)throw Error('type read twice');return item.type;},get media_type(){if(++reads.media>1)throw Error('media read twice');return item.media_type;},get data(){if(++reads.data>1)throw Error('data read twice');return item.data;}});return reads;",
        ),
    ] {
        run_case(
            vm.clone(),
            Case { name, source: source.into(), error: false, options: json!({}) },
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn unawaited_promises_are_rejected_in_output_and_native_arguments() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, fixture_limits())?);
    for source in [
        "text(Promise.resolve(3));",
        "text({nested:Promise.resolve(3)});",
        "return {nested:Promise.resolve(3)};",
        "await tools.structured({nested:Promise.resolve(3)});",
    ] {
        run_case(
            vm.clone(),
            Case {
                name: "unawaited_promise_value",
                source: source.into(),
                error: true,
                options: json!({}),
            },
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn output_cap_counts_content_bytes_without_transport_wrapping() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, fixture_limits())?);
    for (source, content) in [
        ("", vec![]),
        ("text('文\\n');", text_content("文\n")),
        ("try {text('x'.repeat(1000));}catch {}text('文\\n');", text_content("文\n")),
    ] {
        let cap = serde_json::to_vec(&content)?.len();
        for (output_cap, error) in [(cap, false), (cap - 1, true)] {
            run_case(
                vm.clone(),
                Case {
                    name: "output_boundary",
                    source: source.into(),
                    error,
                    options: json!({"output_cap":output_cap}),
                },
            )
            .await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn output_emissions_reject_exact_byte_overflow_without_spending_budget() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, fixture_limits())?);
    let code = CodeTool::new(vm, vec![])?;
    let harness = Harness::builder().build();
    for rejected in ["xxx", "文", "🦀"] {
        for prefix in [None, Some("before")] {
            let mut expected = prefix.map(text_content).unwrap_or_default();
            expected.extend(text_content("ok"));
            let cap = serde_json::to_vec(&expected)?.len();
            let source = format!(
                "{}try {{text({});}} catch {{}} text('ok');",
                prefix.map(|text| format!("text({});", json!(text))).unwrap_or_default(),
                json!(rejected),
            );
            let content = code
                .call(json!({"source":source,"output_cap":cap}), Cx::for_test(&harness))
                .await?;
            ensure!(
                serde_json::to_value(&content)? == serde_json::to_value(&expected)?,
                "rejected emission consumed output budget: {rejected:?}, {prefix:?}"
            );
        }
    }
    harness.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn output_cap_uses_canonical_json_number_bytes() -> Result<()> {
    let path = std::env::var("HARNESS_CODE_GUEST")?;
    let vm = Arc::new(Vm::from_bytes_with_limits(&std::fs::read(path)?, fixture_limits())?);
    let code = CodeTool::new(vm, vec![])?;
    let harness = Harness::builder().build();
    for number in [1e-6, 1e-7, 1e20, 1e21] {
        let expected = harness_core::json_content(number)?;
        let cap = serde_json::to_vec(&expected)?.len();
        let source = format!("return {number};");
        let content =
            code.call(json!({"source":source,"output_cap":cap}), Cx::for_test(&harness)).await?;
        ensure!(
            serde_json::to_value(&content)? == serde_json::to_value(&expected)?,
            "canonical numeric output changed"
        );
        let result =
            code.call(json!({"source":source,"output_cap":cap - 1}), Cx::for_test(&harness)).await;
        ensure!(result.is_err(), "canonical numeric output exceeded its byte cap");
    }
    harness.shutdown().await;
    Ok(())
}
