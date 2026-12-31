mod common;

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use async_trait::async_trait;
use base64::Engine as _;
use common::shown;
use harness_codemode::CodeTool;
use harness_codemode::Vm;
use harness_codemode::VmLimits;
use harness_core::Agent;
use harness_core::Block;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Image;
use harness_core::Message;
use harness_core::NoopJournal;
use harness_core::Policy;
use harness_core::Source;
use harness_core::ToolError;
use harness_core::ToolSet;
use harness_core::ToolSpec;
use harness_core::ToolValue;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolCallReq;
use harness_core::render_text;
use harness_core::text_content;
use harness_middleware::SchemaValidation;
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
impl DynTool for FixtureTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "Harmless local fixture".into(),
            input_schema: if self.name == "echo" {
                json!({"type":"object","required":["text"],"properties":{"text":{"type":"string"}},"additionalProperties":false})
            } else {
                json!({"type":"object"})
            },
        }
    }
    fn output_schema(&self) -> Value {
        match self.name {
            "structured" => {
                json!({"anyOf":[{"type":"object","required":["value","tags"],"properties":{"value":{"type":"integer"},"tags":{"type":"array","items":{"type":"string"}}},"additionalProperties":false},{"type":"array","items":{"type":"integer"}}]})
            }
            "image" => <Image as harness_core::ToolOutput>::schema(),
            "null" => json!({"type": "null"}),
            "empty" => json!({"type": "array", "maxItems": 0}),
            "mixed" => {
                json!({"type": "array", "items": [{"type": "object"}, <Image as harness_core::ToolOutput>::schema()]})
            }
            _ => json!({"type": "string"}),
        }
    }
    async fn invoke(&self, input: Value, cx: Cx) -> harness_core::Result<ToolValue, ToolError> {
        match self.name {
            "echo" => {
                self.trace.effects.fetch_add(1, Ordering::SeqCst);
                Ok(ToolValue::text(input["text"].as_str().unwrap_or_default()))
            }
            "hidden" => {
                self.trace.effects.fetch_add(1, Ordering::SeqCst);
                Ok(ToolValue::text("hidden executed"))
            }
            "missing" => {
                cx.invoke_tool(Arc::new(ToolSet::new(vec![]).unwrap()), "absent", input).await
            }
            "cancel_fail" => Err(Error::Cancelled.into()),
            "shutdown_fail" => Err(Error::ShutDown.into()),
            "huge_error" => Err(ToolError::message("x".repeat(100_000))),
            "journal_fail" => Err(Error::Journal("synthetic journal failure".into()).into()),
            "deny" => Err(ToolError::message("denied tool was executed")),
            "fail" => Err(ToolError::message("fixture failed")),
            "fail_json" => Err(ToolError::Failed(ToolValue::Json(
                json!({"kind": "file_not_found", "path": "/x"}),
            ))),
            "slow" => {
                let _active = Active::new(self.trace.clone());
                self.trace.slow_entered.notify_one();
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(ToolValue::text("slow completed"))
            }
            "large" => Ok(ToolValue::text("x".repeat(100_000))),
            "image" => {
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
                Ok(Image::new(Source::Inline { media_type: "image/png".into(), data }).into())
            }
            "structured" => common::json(if input["kind"] == "array" {
                json!([1, 2, 3])
            } else if input["kind"] == "bad" {
                json!({"value":"wrong","tags":[]})
            } else {
                json!({"value":7,"tags":["a","b"]})
            }),
            "null" => common::json(Value::Null),
            "empty" => Ok(ToolValue::Parts(Vec::new())),
            "mixed" => Ok(ToolValue::Parts(vec![
                harness_core::Part::Json(json!({"count":3})),
                Image::new(Source::Inline { media_type: "image/png".into(), data: PNG.into() })
                    .into(),
            ])),
            _ => Err(ToolError::message("unknown fixture")),
        }
    }
}
struct Observe(Arc<Trace>, &'static str);
#[async_trait]
impl Middleware<ToolCall> for Observe {
    async fn handle(
        &self,
        req: ToolCallReq,
        next: Next<ToolCall>,
    ) -> harness_core::Result<ToolValue, ToolError> {
        self.0.calls.lock().map_err(|e| ToolError::message(e.to_string()))?.push(json!({"layer":self.1,"name":req.name,"agent":req.cx.agent_id().to_string(),"call_id":req.id(),"parent_id":common::parent(&req),"cx_id":req.cx.tool_use_id(),"input":req.input}));
        tokio::time::sleep(Duration::from_millis(1)).await;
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
        if req.name == "deny" {
            return Err(ToolError::message("fixture approval denied"));
        }
        next.run(req).await
    }
}
struct RunOnce;
#[async_trait]
impl Policy for RunOnce {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "RunOnce".into()
    }

    async fn run(&self, session: &mut harness_core::Session) -> harness_core::Result<Arc<Message>> {
        let request = session.build_request().await?;
        session.call(request).await?;
        session.dispatch(NonZeroUsize::MIN).await?;
        Ok(session
            .history()
            .last()
            .cloned()
            .ok_or_else(|| Error::Failed("missing results".into()))?)
    }
}
/// Longer than anything here takes unless it is stuck.
const GUARD: Duration = Duration::from_secs(60);

/// The media type and the data of the inline image `block` is, if it is one.
fn inline(block: &Block) -> Option<(&str, &str)> {
    match &block.as_image()?.source {
        Source::Inline { media_type, data } => Some((media_type, data)),
        _ => None,
    }
}

fn fixture_limits() -> VmLimits {
    VmLimits {
        // However fast the machine, a program that never ends runs into its deadline first.
        max_fuel: u64::MAX >> 1,
        max_qjs_memory: 8 * 1024 * 1024,
        max_wasm_memory: 32 * 1024 * 1024,
        max_bridge_bytes: 64 * 1024,
        max_output_bytes: 16 * 1024,
        max_image_decoded_bytes: 12 * 1024,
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
    let vm = Arc::new(Vm::new(fixture_limits())?);
    let mut cases = vec![
        Case{name:"undeclared_tool",source:"await callTool('hidden',{});".into(),error:true,options:json!({})},
        Case{name:"caught_cancel",source:"try{await tools.cancel_fail({});}catch(e){return 'caught success';}".into(),error:false,options:json!({})},
        Case{name:"caught_shutdown",source:"try{await tools.shutdown_fail({});}catch(e){return 'caught success';}".into(),error:false,options:json!({})},
        Case{name:"guest_diagnostic_bound",source:"throw Error('x'.repeat(100000));".into(),error:true,options:json!({})},
        Case{name:"oversized_native_error",source:"await tools.huge_error({});".into(),error:true,options:json!({})},
        Case{name:"image_helper_extra_fields",source:"image({...tools.image({}),extra:true});".into(),error:true,options:json!({})},
        Case{name:"caught_journal",source:"try{await tools.journal_fail({});}catch(e){return 'caught success';}".into(),error:false,options:json!({})},
        Case { name:"explicit_null",source:"return await tools.null({});".into(),error:false,options:json!({}) },
        Case { name:"empty_content",source:"return (await tools.empty({})).length;".into(),error:false,options:json!({}) },
        Case { name:"mixed_json_image",source:"const r=await tools.mixed({}); image(r[1]); return r[0].count;".into(),error:false,options:json!({}) },
        Case { name:"image_bad_base64",source:"image({type:'image',media_type:'image/png',data:'!invalid!'});".into(),error:true,options:json!({}) },
        Case { name:"image_declared_type_ignored",source:"const r=await tools.image({}); r.media_type='image/svg+xml'; image(r);".into(),error:false,options:json!({}) },
        Case { name:"image_mime_signature_mismatch",source:"const r=await tools.image({}); r.media_type='image/jpeg'; image(r);".into(),error:false,options:json!({}) },
        Case { name:"image_extra_fields",source:"const r=await tools.image({}); image({...r,extra:true});".into(),error:false,options:json!({}) },
        Case { name:"partial_output_kept",source:"image(await tools.image({})); text('kept'); throw Error('later failure');".into(),error:true,options:json!({}) },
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
        Case { name:"quickjs_memory_bound",source:"return 'x'.repeat(16000000);".into(),error:true,options:json!({}) },
        Case { name:"limits_are_not_inputs",source:"return 1;".into(),error:true,options:json!({"qjs_memory":128*1024*1024}) },
        Case { name:"guest_output_bound",source:"return 'x'.repeat(17000);".into(),error:true,options:json!({}) },
        Case { name:"native_output_bound",source:"return await tools.large({});".into(),error:true,options:json!({}) },
        Case { name:"completed_effect_survives_failure",source:"await tools.echo({text:'completed'}); throw Error('later failure');".into(),error:true,options:json!({}) },
        Case { name:"call_count_bound",source:"for(let i=0;i<33;i++) await tools.echo({text:'x'});".into(),error:true,options:json!({}) },
        Case { name:"input_bound",source:" ".repeat(65537),error:true,options:json!({}) },
        Case { name:"stack_bound",source:"function f(){return f()+1;} return f();".into(),error:true,options:json!({}) },
        Case { name:"code_is_not_among_its_tools",source:"await callTool('code',{source:'return 1;'});".into(),error:true,options:json!({}) },
        Case { name:"promise_resolve",source:"return Promise.resolve(7);".into(),error:false,options:json!({}) },
        Case { name:"instance_writes",source:"globalThis.saved=7; return saved;".into(),error:false,options:json!({}) },
        Case { name:"fresh_instance",source:"return typeof saved;".into(),error:false,options:json!({}) },
        Case { name:"output_order",source:"text('before'); image(await tools.image({})); text('after');".into(),error:false,options:json!({}) },
        Case { name:"image_requires_tag",source:"image({__handle:999});".into(),error:true,options:json!({}) },
        Case { name:"host_image_count",source:"const r=await tools.image({}); for(let i=0;i<33;i++) image(r);".into(),error:true,options:json!({}) },
        Case { name:"image_output_byte_bound",source:"const r=await tools.image({large:true}); for(let i=0;i<20;i++) image(r);".into(),error:true,options:json!({}) },
        Case { name:"guest_output_item_envelope_bound",source:"for(let i=0;i<1025;i++) text('');".into(),error:true,options:json!({}) },
    ];
    cases.extend([
        Case{name:"settled_cancel",source:"return (await Promise.allSettled([tools.cancel_fail({})])).map(r=>r.status);".into(),error:false,options:json!({})},
        Case{name:"settled_shutdown",source:"return (await Promise.allSettled([tools.shutdown_fail({})])).map(r=>r.status);".into(),error:false,options:json!({})},
        Case{name:"settled_journal",source:"return (await Promise.allSettled([tools.journal_fail({})])).map(r=>r.status);".into(),error:false,options:json!({})},
        Case{name:"private_helper_state",source:"return [typeof __native,typeof __items,typeof start,typeof pending];".into(),error:false,options:json!({})},
        Case{name:"helper_intrinsic_isolation",source:"try{JSON.stringify=()=>'{\"items\":[]}';}catch{} try{Array.prototype.toJSON=()=>[];}catch{} try{Promise.prototype.then=()=>null;}catch{} text('kept'); return await tools.structured({kind:'object'});".into(),error:false,options:json!({})},
        Case{name:"text_promise_rejected",source:"text(Promise.resolve(3));".into(),error:true,options:json!({})},
        Case{name:"stalled_promise",source:"await new Promise(()=>{});".into(),error:true,options:json!({})},
        Case{name:"stalled_by_a_rejection",source:"Promise.reject(Error('the cause')); await new Promise(()=>{});".into(),error:true,options:json!({})},
        Case{name:"microtask_loop_bound",source:"await new Promise(()=>{const tick=()=>{Promise.resolve().then(tick);};tick();});".into(),error:true,options:json!({})},
        // Each round leaves a promise waiting on the next one's, until the heap is full.
        Case{name:"microtask_chain_bound",source:"await new Promise(()=>{const tick=()=>Promise.resolve().then(tick);tick();});".into(),error:true,options:json!({})},
        Case{name:"floating_continuation_discarded",source:"Promise.resolve().then(()=>text('lost continuation')); return 3;".into(),error:false,options:json!({})},
        Case{name:"getter_continuation_discarded",source:"return {get value(){Promise.resolve().then(()=>text('getter continuation'));return 3;}};".into(),error:false,options:json!({})},
        Case{name:"large_arguments",source:"try{await tools.echo({text:'x'.repeat(70000)});return 'ok';}catch(e){return e.message;}".into(),error:false,options:json!({})},
        Case{name:"long_tool_name",source:"try{await callTool('x'.repeat(200),{});}catch(e){return e.message;}".into(),error:false,options:json!({})},
        Case{name:"heap_exhaustion",source:"return 'x'.repeat(30e6).length;".into(),error:true,options:json!({})},
        Case{name:"unhandled_rejection",source:"Promise.reject(Error('floating rejection')); return 3;".into(),error:true,options:json!({})},
        Case{name:"null_value",source:"return (await tools.null({})) === null;".into(),error:false,options:json!({})},
        Case{name:"exit_in_to_json",source:"text('kept'); return {toJSON(){ exit(); }};".into(),error:false,options:json!({})},
        Case{name:"exit_after_caught_exit_in_to_json",source:"return {toJSON(){ try{exit()}catch{}; return 'after'; }};".into(),error:false,options:json!({})},
        Case{name:"exit_in_error_getter",source:"const e=new Error('x'); Object.defineProperty(e,'message',{get(){exit()}}); throw e;".into(),error:false,options:json!({})},
        Case{name:"non_error_throw",source:"throw Object.assign(Object.create(null), {code: 42});".into(),error:true,options:json!({})},
        Case{name:"stack_read_once",source:"const e=new Error('m'); Object.defineProperty(e,'stack',{get(){ text('injected'); return 'S'}}); throw e;".into(),error:true,options:json!({})},
        Case{name:"failure_value",source:"try { await tools.fail_json({}); } catch (e) { return [e.message, e.tool, e.value.kind]; }".into(),error:false,options:json!({})},
        Case{name:"console_output",source:"console.log('a', 1, {b:2}, [3]); text('t'); console.error(new TypeError('e')); console.warn(undefined, null); return 'r';".into(),error:false,options:json!({})},
        Case{name:"console_in_failure",source:"console.info('before'); throw Error('boom');".into(),error:true,options:json!({})},
        Case{name:"text_primitives",source:"text(undefined); text(null); text(5); text('s'); return true;".into(),error:false,options:json!({})},
        Case{name:"exit_in_loop",source:"for (let i = 0; ; i++) { text(i); if (i === 2) exit(); }".into(),error:false,options:json!({})},
        Case{name:"exit_in_callback",source:"await tools.echo({text:'1'}).then(() => exit()); text('unreached');".into(),error:false,options:json!({})},
        Case{name:"exit_caught",source:"try { exit(); } catch {} try { text('after'); } catch {} try { await tools.echo({text:'late'}); } catch {} console.log('late'); return 'late';".into(),error:false,options:json!({})},
        Case{name:"exit_cancels_calls",source:"tools.slow({}); await Promise.resolve(); exit();".into(),error:false,options:json!({})},
        Case{name:"no_argument_call",source:"return await tools.null();".into(),error:false,options:json!({})},
        Case{name:"declarations_shadow_globals",source:"const tools = 2; let text = 3; function exit() { return 4; } return tools + text + exit();".into(),error:false,options:json!({})},
        Case{name:"rejection_stack",source:"\n\nawait tools.fail({});".into(),error:true,options:json!({})},
        Case{name:"call_tool_rejection_stack",source:"\nawait callTool('fail', {});".into(),error:true,options:json!({})},
        Case{name:"returned_image",source:"return await tools.image({});".into(),error:false,options:json!({})},
        Case{name:"nested_returned_image",source:"return [await tools.image({})];".into(),error:true,options:json!({})},
    ]);
    for case in cases {
        run_case(vm.clone(), case).await?;
    }
    let dir = tempfile::tempdir()?;
    let command = format!("cd '{}' && printf 'wasm-shell-ok'", dir.path().display());
    run_case(vm.clone(),Case {name:"explicit_bash",source:format!("const r=await tools.bash({{command:{}}}); if(typeof r!=='object') throw Error('bash did not return an object'); return r;",serde_json::to_string(&command)?),error:false,options:json!({})}).await?;
    let count = Arc::strong_count(&vm);
    ensure!(count == 1, "VM escaped a case: {count}");
    Ok(())
}

/// The clock moves only once everything waits, so a program reaches its tool call before its
/// deadline however slow the machine is.
#[tokio::test(start_paused = true)]
async fn a_run_waiting_on_a_tool_call_can_be_stopped() -> Result<()> {
    let vm = Arc::new(Vm::new(fixture_limits())?);
    for case in [
        Case {
            name: "host_deadline",
            source: "await tools.slow({});".into(),
            error: true,
            options: json!({"timeout_ms":100}),
        },
        Case {
            name: "timeout_keeps_output",
            source: "text('before'); console.log('logged'); await tools.slow({});".into(),
            error: true,
            options: json!({"timeout_ms":100}),
        },
    ] {
        run_case(vm.clone(), case).await?;
    }
    cancellation(vm).await
}
fn setup(
    vm: Arc<Vm>,
    input: Value,
    trace: Arc<Trace>,
) -> (Harness, Agent, Arc<ScriptedProvider>, Arc<MemoryJournal>) {
    let journal = Arc::new(MemoryJournal::new());
    let harness = Harness::builder(journal.clone())
        .layer_tool(Arc::new(Observe(trace.clone(), "runtime")))
        .layer_tool(Arc::new(SchemaValidation::new()))
        .layer_tool(Arc::new(Gate))
        .build();
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use("code-1", "code", input)]));
    let mut native: Vec<Arc<dyn DynTool>> = vec![Arc::new(
        harness_tools::BashTool::new(std::env::temp_dir(), harness_tools::BashOptions::default())
            .unwrap(),
    )];
    for name in [
        "echo",
        "deny",
        "slow",
        "fail",
        "fail_json",
        "large",
        "image",
        "structured",
        "null",
        "empty",
        "mixed",
        "cancel_fail",
        "journal_fail",
        "shutdown_fail",
        "huge_error",
        "missing",
    ] {
        native.push(Arc::new(FixtureTool { name, trace: trace.clone() }));
    }
    let code = Arc::new(common::code_tool(vm, native).build().unwrap());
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
    let handle = harness.spawn(agent).prompt("offline code fixture").execute().await?;
    let id = handle.id().to_string();
    let joined = tokio::time::timeout(GUARD, handle.join()).await?;
    harness.shutdown().await;
    let message =
        joined.map_err(|error| anyhow!("{}: unexpected agent failure {error}", case.name))?;
    let result = message
        .content
        .iter()
        .find_map(Block::as_tool_result)
        .ok_or_else(|| anyhow!("missing paired code result"))?;
    ensure!(
        result.id == "code-1" && result.is_error == case.error,
        "{}: unexpected status {}: {}",
        case.name,
        result.is_error,
        render_text(&result.content)
    );
    ensure!(
        provider.requests()[0].tools.len() == 1 && provider.requests()[0].tools[0].name == "code",
        "advertisement was not code-only"
    );
    let calls = trace.calls.lock().map_err(|e| anyhow!(e.to_string()))?;
    ensure!(
        calls.iter().all(|c| c["agent"] == id
            && c["cx_id"] == "code-1"
            && ((c["name"] == "code" && c["call_id"] == "code-1" && c["parent_id"].is_null())
                || (c["parent_id"] == "code-1"
                    && c["call_id"].as_str().is_some_and(|id| id.starts_with("invoke-"))))),
        "context changed"
    );
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "work leaked");
    let history = journal
        .records()
        .iter()
        .filter_map(|r| match &*r.event {
            Event::MessageAppended(e) => Some(e.message.clone()),
            _ => None,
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
    let text = common::body(&result.content);
    match case.name {
        "getter_snapshot" | "to_json_snapshot" => ensure!(text == "{\"value\":1}", "returned value was serialized more than once: {text}"),
        "nested_then_getter_snapshot" => ensure!(text == "{\"nested\":{\"then\":1}}", "Promise validation reread a JSON getter: {text}"),
        "text_then_getter_snapshot" => ensure!(text == "{\"then\":1}", "text validation reread a JSON getter: {text}"),
        "argument_then_getter_snapshot" => ensure!(text == "1", "argument validation reread a JSON getter: {text}"),
        "image_getter_snapshot" => ensure!(result.content.len() == 3 && matches!(result.content[1], Block::Image(_)) && text.ends_with("{\"type\":1,\"media\":1,\"data\":1}"), "image fields were evaluated more than once: {text}"),
        "unawaited_promise_value" => ensure!(text.contains("Await Promise"), "Promise was emitted or passed as an empty object: {text}"),
        "undeclared_tool" => ensure!(text.contains("unknown tool: hidden")&&trace.effects.load(Ordering::SeqCst)==0&&!calls.iter().any(|call|call["name"]=="hidden"),"capability list bypassed"),
        "caught_cancel" | "caught_shutdown" | "caught_journal" => ensure!(text == "caught success", "a tool's error was not the script's to catch: {text}"),
        "settled_cancel" | "settled_shutdown" | "settled_journal" => ensure!(text == "[\"rejected\"]", "a tool's error did not reject its call: {text}"),
        "limits_are_not_inputs" => ensure!(text.contains("qjs_memory"), "the model set a limit: {text}"),
        "guest_diagnostic_bound" => ensure!(text.starts_with("Error: xxx") && text.ends_with("(truncated)") && text.len()<=4096,"guest diagnostic escaped bound: {text}"),
        "oversized_native_error" => ensure!(text.contains("xxx") && text.ends_with("(truncated)") && text.len()<=4096,"native error was not bounded: {text}"),
        "image_helper_extra_fields" => ensure!(text.contains("image() takes"),"an unawaited image was accepted: {text}"),
        "image_declared_type_ignored" | "image_mime_signature_mismatch" | "image_extra_fields" => ensure!(result.content.iter().any(|b| inline(b).is_some_and(|(media_type, _)| media_type == "image/png")), "the image's own type was not kept"),
        "media_default_at_limit" => ensure!(result.content.iter().find_map(inline).is_some_and(|(_, data)|base64::engine::general_purpose::STANDARD.decode(data).unwrap().len()==2*1024*1024),"default image boundary rejected"),
        "media_default_over_limit" => ensure!(text.contains("the image exceeds the image size limit"),"decoded image limit bypassed"),
        "explicit_null" => ensure!(text=="null", "null lost: {text}"),
        "empty_content" => ensure!(text == "0", "an empty list did not reach the script as an empty array: {text}"),
        "mixed_json_image" => ensure!(text == "3" && result.content.iter().any(|b| matches!(b, Block::Image(_))), "a list did not reach the script as an array: {text}"),
        "partial_output_kept" => ensure!(result.content.iter().any(|b| matches!(b, Block::Image(_))) && text.starts_with("kept\nScript error:\nError: later failure"), "partial output lost: {text}"),
        "host_image_count" => ensure!(text.contains("the output has as many images as it may"),"host did not bound image expansion"),
        "image_output_byte_bound" => ensure!(text.contains("the output exceeds the output limit"),"image bytes escaped the output bound"),
        "private_helper_state" => ensure!(text=="[\"undefined\",\"undefined\",\"undefined\",\"undefined\"]","helper state leaked"),
        "helper_intrinsic_isolation" => ensure!(text == "==> text 1/2 <==\nkept\n==> text 2/2 <==\n{\"value\":7,\"tags\":[\"a\",\"b\"]}","intrinsic mutation corrupted canonical output: {text}"),
        "text_promise_rejected" => ensure!(text.contains("Await Promise"),"Promise silently emitted as empty object"),
        "stalled_promise" => ensure!(text.contains("cannot settle"),"stalled Promise was not diagnosed"),
        "stalled_by_a_rejection" => ensure!(text.contains("Unhandled Promise rejection: Error: the cause"),"the rejection was hidden: {text}"),
        "microtask_loop_bound" => ensure!(text.contains("Promise job count exceeds bound (100000)"),"microtasks were not bounded: {text}"),
        "microtask_chain_bound" => ensure!(!text.contains("timeout"),"a chain of promises was not bounded: {text}"),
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
            ensure!(text.contains("discarded queued Promise continuations") && !text.contains("ran late catch") && text.starts_with("{\"value\":1}"), "handled late rejection flushed jobs or reserialized getters");
        }
        "large_arguments" => ensure!(text.contains("exceeds the bridge limit") && trace.effects.load(Ordering::SeqCst)==1, "large arguments did not reach the tool: {text}"),
        "long_tool_name" => ensure!(text.starts_with("unknown tool: xxx"), "a long name was not an unknown tool: {text}"),
        "heap_exhaustion" => ensure!(text.contains("out of memory") && !text.contains("backtrace") && text.len()<512, "heap exhaustion was not reported plainly: {text}"),
        "unhandled_rejection" => ensure!(text.contains("Unhandled Promise rejection") && text.contains("floating rejection"),"unhandled rejection became success"),
        "fresh_instance" => ensure!(text=="undefined","state persisted"),
        "null_value" => ensure!(text=="true", "a null result did not reach the script as null: {text}"),
        "timeout_keeps_output" => ensure!(text=="before\n<console_output>\nlogged\n</console_output>\nCode mode: cancelled 1 unfinished tool calls and discarded 0 unread results.\nScript error:\nthe program ran past its 100 ms timeout", "a timed-out run lost its output: {text}"),
        "exit_in_to_json" => ensure!(text == "kept", "exit() while serializing the return value failed the run: {text}"),
        "exit_after_caught_exit_in_to_json" => ensure!(text.is_empty(), "exit() while serializing the return value failed the run: {text}"),
        "exit_in_error_getter" => ensure!(text.is_empty(), "exit() while describing an error failed the run: {text}"),
        "non_error_throw" => ensure!(text == r#"{"code":42}"#, "a thrown value was not described as JSON: {text}"),
        "stack_read_once" => ensure!(text.matches("injected").count() == 1, "the stack was read more than once: {text}"),
        "failure_value" => ensure!(text == r#"["tools.fail_json failed: {\"kind\":\"file_not_found\",\"path\":\"/x\"}","fail_json","file_not_found"]"#, "a failure's value did not reach the script: {text}"),
        "console_output" => ensure!(text=="==> text 1/2 <==\nt\n==> text 2/2 <==\nr\n<console_output>\na 1 {\"b\":2} [3]\nTypeError: e\nundefined null\n</console_output>", "console output: {text}"),
        "console_in_failure" => ensure!(text.starts_with("<console_output>\nbefore\n</console_output>\nScript error:\nError: boom"), "console output lost on failure: {text}"),
        "text_primitives" => ensure!(text=="==> text 1/5 <==\nundefined\n==> text 2/5 <==\nnull\n==> text 3/5 <==\n5\n==> text 4/5 <==\ns\n==> text 5/5 <==\ntrue", "primitives: {text}"),
        "exit_in_loop" => ensure!(text=="==> text 1/3 <==\n0\n==> text 2/3 <==\n1\n==> text 3/3 <==\n2", "exit did not end the loop: {text}"),
        "exit_in_callback" => ensure!(text.is_empty() && trace.effects.load(Ordering::SeqCst)==1, "exit in a callback: {text}"),
        "exit_caught" => ensure!(text.is_empty() && trace.effects.load(Ordering::SeqCst)==0, "a caught exit let the program go on: {text}"),
        "exit_cancels_calls" => ensure!(text=="Code mode: cancelled 1 unfinished tool calls and discarded 0 unread results.", "exit left a call running: {text}"),
        "no_argument_call" => ensure!(text == "null" && calls.iter().any(|c| c["name"] == "null" && c["input"] == json!({})), "a call without arguments did not pass {{}}: {text}"),
        "declarations_shadow_globals" => ensure!(text == "9", "the program could not redeclare a global: {text}"),
        "rejection_stack" => ensure!(text.starts_with("Error: tools.fail failed: fixture failed\n    at <anonymous> (eval_script:3:"), "a rejection did not name its call and line: {text}"),
        "call_tool_rejection_stack" => ensure!(text.starts_with("Error: tools.fail failed: fixture failed\n    at <anonymous> (eval_script:2:"), "a callTool rejection did not name its call and line: {text}"),
        "returned_image" => ensure!(text.is_empty() && result.content.len() == 2 && matches!(result.content[1], Block::Image(_)), "a returned image was not output as one: {text}"),
        "nested_returned_image" => ensure!(text.contains("holds a NativeImage") && !result.content.iter().any(|b| matches!(b, Block::Image(_))), "an image inside a return value was accepted: {text}"),
        "call_count_bound" => ensure!(text.contains("as many tool calls as it may (32)"), "the call limit was not named: {text}"),
        "output_order" => ensure!(result.content.len()==3 && result.content[0].as_text().is_some() && matches!(result.content[1], Block::Image(_)) && result.content[2].as_text().is_some(), "output reordered"),
        "cpu_deadline" | "host_deadline" => ensure!(text.contains("the program ran past its 100 ms timeout"),"timeout did not interrupt tool work: {text}"),
        "serial_await_middleware" => ensure!(
            text == "[\"one\",\"two\"]"
                && calls.iter().filter(|c| c["name"] == "echo").count() == 4,
            "serial chain failed"
        ),
        "structured_object" => ensure!(text == "9", "structured object not usable"),
        "structured_array" => ensure!(text == "6", "structured array not usable"),
        "image_forwarding" => ensure!(
            result.content.iter().any(|b| inline(b)
                .is_some_and(|(_, data)| data == "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR4nGNgAAIAAAUAAXpeqz8AAAAASUVORK5CYII=")),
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
    let handle = harness.spawn(agent).prompt("cancel fixture").execute().await?;
    tokio::time::timeout(GUARD, trace.slow_entered.notified()).await?;
    // With the clock paused, this returns once the guest too waits for the call.
    tokio::time::sleep(Duration::from_millis(20)).await;
    handle.cancel();
    let result = tokio::time::timeout(GUARD, handle.join()).await?;
    ensure!(matches!(result, Err(Error::Cancelled)), "unexpected cancel: {:?}", result.err());
    let snapshot = handle.snapshot();
    ensure!(
        snapshot.history.last().is_some_and(|m| m
            .content
            .iter()
            .any(|b| b.as_tool_result().is_some_and(|r| r.id == "code-1" && r.is_error))),
        "cancel did not settle outer result"
    );
    harness.shutdown().await;
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "cancel left active work");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cpu_loop_cancellation_keeps_a_single_worker_responsive() -> Result<()> {
    // A program that did not yield would run out of fuel before anything else ran.
    let vm = Arc::new(Vm::new(VmLimits { max_fuel: 500_000_000, ..fixture_limits() })?);
    let trace = Arc::new(Trace::default());
    let source = "await tools.echo({text:'x'}); while(true){}";
    let (harness, agent, _, _) = setup(vm, json!({"source":source}), trace.clone());
    let handle = harness.spawn(agent).prompt("CPU cancellation").execute().await?;
    while trace.effects.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    // Lets the program get from the call into its loop.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    handle.cancel();
    ensure!(
        matches!(tokio::time::timeout(GUARD, handle.join()).await?, Err(Error::Cancelled)),
        "CPU cancel did not settle"
    );
    ensure!(
        handle.snapshot().history.last().is_some_and(|m| m
            .content
            .iter()
            .any(|b| b.as_tool_result().is_some_and(|r| r.is_error && r.id == "code-1"))),
        "CPU cancel pairing missing"
    );
    harness.shutdown().await;
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "CPU cancel leaked tool work");
    Ok(())
}

#[tokio::test]
async fn unregistered_native_model_calls_fail_lookup() -> Result<()> {
    let trace = Arc::new(Trace::default());
    let provider = Arc::new(ScriptedProvider::new([Step::tool_use(
        "direct",
        "echo",
        json!({"text":"should not execute"}),
    )]));
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let agent = Agent::new(provider.clone(), Arc::new(RunOnce));
    let handle = harness.spawn(agent).prompt("direct native gate").execute().await?;
    let message = handle.join().await?;
    let result = message.content[0].as_tool_result().unwrap();
    ensure!(
        result.is_error && render_text(&result.content).contains("unknown tool: echo"),
        "unregistered tool did not fail lookup"
    );
    ensure!(trace.effects.load(Ordering::SeqCst) == 0, "direct tool executed");
    ensure!(provider.requests()[0].tools.is_empty(), "unexpected native advertisement");
    harness.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_defaults_support_bounded_screenshot_media() -> Result<()> {
    let vm = Arc::new(Vm::new(VmLimits::default())?);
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
async fn runtime_shutdown_during_a_tool_call_stops_it_with_the_shutdown_cause() -> Result<()> {
    let vm = Arc::new(Vm::new(fixture_limits())?);
    let trace = Arc::new(Trace::default());
    let (harness, agent, _, _) =
        setup(vm, json!({"source":"return await tools.slow({});"}), trace.clone());
    let handle = harness.spawn(agent).prompt("shutdown fixture").execute().await?;
    tokio::time::timeout(GUARD, trace.slow_entered.notified()).await?;
    tokio::time::timeout(GUARD, harness.shutdown()).await?;
    ensure!(
        matches!(tokio::time::timeout(GUARD, handle.join()).await?, Err(Error::ShutDown)),
        "runtime shutdown lost its cause"
    );
    ensure!(trace.active.load(Ordering::SeqCst) == 0, "shutdown left host work running");

    let snapshot = handle.snapshot();
    harness_testing::check_tool_pairing(&snapshot.history).map_err(anyhow::Error::msg)?;
    ensure!(
        snapshot.history.last().is_some_and(|message| message.content.iter().any(|b| b
            .as_tool_result()
            .is_some_and(|result| result.id == "code-1"
                && result.is_error
                && render_text(&result.content).contains("unknown outcome")))),
        "shutdown did not append an unknown-outcome outer result"
    );
    Ok(())
}

#[tokio::test]
async fn final_serialization_rechecks_rejections_and_overflow_without_running_late_jobs()
-> Result<()> {
    let vm = Arc::new(Vm::new(fixture_limits())?);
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
    let vm = Arc::new(Vm::new(fixture_limits())?);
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
    let vm = Arc::new(Vm::new(fixture_limits())?);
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

/// A code tool with no tools whose output is capped at `cap` bytes.
fn capped(cap: usize) -> Result<CodeTool> {
    let vm = Vm::new(VmLimits { max_output_bytes: cap, ..fixture_limits() })?;
    Ok(common::code_tool(Arc::new(vm), vec![]).build()?)
}

#[tokio::test]
async fn output_cap_counts_content_bytes_without_transport_wrapping() -> Result<()> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    for (source, content) in [
        ("", vec![]),
        ("text('文\\n');", text_content("文\n")),
        ("try {text('x'.repeat(1000));}catch {}text('文\\n');", text_content("文\n")),
    ] {
        let cap = serde_json::to_vec(&content)?.len();
        for (cap, fits) in [(cap, true), (cap - 1, false)] {
            let result =
                capped(cap)?.invoke(json!({"source":source}), Cx::for_test(&harness)).await;
            ensure!(result.is_ok() == fits, "{source:?} under a {cap}-byte cap: {result:?}");
        }
    }
    harness.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn output_emissions_reject_exact_byte_overflow_without_spending_budget() -> Result<()> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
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
            let content =
                capped(cap)?.invoke(json!({"source":source}), Cx::for_test(&harness)).await?;
            let text = common::body(&content);
            ensure!(
                text.ends_with("ok") && !text.contains(rejected),
                "rejected emission consumed output budget: {rejected:?}, {prefix:?}: {text}"
            );
        }
    }
    harness.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn returned_numbers_are_their_javascript_text_within_the_cap() -> Result<()> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    for (number, written) in
        [(1e-6, "0.000001"), (1e-7, "1e-7"), (1e20, "100000000000000000000"), (1e21, "1e+21")]
    {
        let cap = serde_json::to_vec(&text_content(written))?.len();
        let source = format!("return {number};");
        let content = capped(cap)?.invoke(json!({"source":source}), Cx::for_test(&harness)).await?;
        ensure!(common::body(&content) == written, "{number} was not written as JavaScript does");
        let result =
            capped(cap - 1)?.invoke(json!({"source":source}), Cx::for_test(&harness)).await;
        ensure!(result.is_err(), "canonical numeric output exceeded its byte cap");
    }
    harness.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn deep_recursion_fails_the_run_with_a_short_error() -> Result<()> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    // QuickJS's own limit raises an error the program could catch; past the WebAssembly stack
    // limit, the run traps.
    for (qjs_stack, expected) in [
        (VmLimits::default().max_qjs_stack, "Maximum call stack size exceeded"),
        (VmLimits::MAX_QJS_STACK, "call stack exhausted"),
    ] {
        let limits = VmLimits { max_qjs_stack: qjs_stack, ..fixture_limits() };
        let code = common::code_tool(Arc::new(Vm::new(limits)?), vec![]).build()?;
        let source = "function f(n){return n===0?0:1+f(n-1);} return f(1e7);";
        let error =
            code.invoke(json!({"source": source}), Cx::for_test(&harness)).await.unwrap_err();
        let error = error.to_string();
        ensure!(error.contains(expected) && error.len() <= 4096, "unexpected failure: {error}");
        let after = code.invoke(json!({"source": "return 1;"}), Cx::for_test(&harness)).await?;
        ensure!(common::body(&after) == "1", "the next run failed");
    }
    harness.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_program_that_uses_up_its_fuel_fails() -> Result<()> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let limits = VmLimits { max_fuel: 100_000_000, ..fixture_limits() };
    let code = common::code_tool(Arc::new(Vm::new(limits)?), vec![]).build()?;
    let error = code.invoke(json!({"source":"while(true){}"}), Cx::for_test(&harness)).await;
    let error = error.unwrap_err().to_string();
    ensure!(error.contains("all fuel consumed"), "unexpected failure: {error}");
    harness.shutdown().await;
    Ok(())
}

/// The program calls into the host with the WebAssembly stack nearly used up, where the host
/// needs room of its own.
#[tokio::test]
async fn a_large_webassembly_stack_leaves_room_for_the_host() -> Result<()> {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let nested = "[".repeat(100) + &"]".repeat(100);
    let source = format!(
        "let deep = 0; const f = n => {{ try {{ return f(n + 1); }} catch (e) {{ \
         if (deep++ === 0) text({nested}); throw e; }} }}; try {{ f(0); }} catch {{}} return deep > 0;"
    );
    for max_wasm_stack in [2 << 20, 8 << 20] {
        let limits =
            VmLimits { max_wasm_stack, max_qjs_stack: VmLimits::MAX_QJS_STACK, ..fixture_limits() };
        let code = common::code_tool(Arc::new(Vm::new(limits)?), vec![]).build()?;
        let out = code.invoke(json!({"source": source}), Cx::for_test(&harness)).await?;
        ensure!(common::body(&out).contains("true"), "{}", common::body(&out));
    }
    harness.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn invalid_inputs_are_reported_as_such() -> Result<()> {
    let code = common::code_tool(Arc::new(Vm::new(fixture_limits())?), vec![]).build()?;
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    for (input, expected) in [
        (json!({"source": 7}), "invalid type: integer `7`, expected a string"),
        (json!({"source": "return 1;", "timeout_ms": 0}), "`timeout_ms` is not an integer"),
        (json!({"source": "return 1;", "timeout_ms": 1.5}), "invalid type: floating point"),
        (json!({"source": "return 1;", "timeout_ms": 600_001}), "from 1 to 600000"),
        (json!({"source": "return 1;", "qjs_memory": 1}), "unknown field `qjs_memory`"),
    ] {
        let error = code.invoke(input, Cx::for_test(&harness)).await.unwrap_err().to_string();
        ensure!(error.contains("invalid arguments") && error.contains(expected), "{error}");
    }
    harness.shutdown().await;
    Ok(())
}

/// An array nested `levels` deep.
fn nested(levels: usize) -> Value {
    (1..levels).fold(json!([]), |inner, _| Value::Array(vec![inner]))
}

/// Succeeds, or fails, with JSON nested as deep as its input says.
struct Nests;
#[async_trait]
impl DynTool for Nests {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "nests".into(),
            description: "Nests.".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    fn output_schema(&self) -> Value {
        json!({})
    }
    async fn invoke(&self, input: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let value = ToolValue::Json(nested(input["levels"].as_u64().unwrap_or(1) as usize));
        if input["fail"] == true { Err(ToolError::Failed(value)) } else { Ok(value) }
    }
}

/// 127 levels is the most `serde_json` parses.
#[tokio::test]
async fn json_nested_too_deep_is_an_error_the_program_can_catch() -> Result<()> {
    let code = common::code_tool(Arc::new(Vm::new(fixture_limits())?), vec![Arc::new(Nests)]);
    let code = code.build()?;
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let nest = "const nest = n => { let v = []; for (let i = 1; i < n; i++) v = [v]; return v; };";
    for (levels, source, expected) in [
        (127, "return typeof await tools.nests({levels: N});", "object"),
        (
            128,
            "return typeof await tools.nests({levels: N});",
            "result nests more than 127 levels deep",
        ),
        (128, "return await tools.nests({levels: N, fail: true});", "error nests more than 127"),
        (126, "return typeof await tools.nests({deep: nest(N)});", "object"),
        (127, "return typeof await tools.nests({deep: nest(N)});", "arguments are not valid JSON"),
        (5000, "return typeof await tools.nests({deep: nest(N)});", "call stack exhausted"),
        // The guest makes text of what it outputs, so the host parses a string.
        (128, "text(nest(N));", "[[[["),
        (128, "return nest(N);", "[[[["),
        (128, "image(nest(N));", "output is not valid JSON"),
    ] {
        let source = format!("{nest}\n{}", source.replace('N', &levels.to_string()));
        let result = code.invoke(json!({"source": source}), Cx::for_test(&harness)).await;
        let text = match &result {
            Ok(value) => common::body(value),
            Err(error) => error.to_string(),
        };
        ensure!(text.contains(expected), "{levels} levels: {source}: {text}");
    }
    harness.shutdown().await;
    Ok(())
}

#[test]
fn a_schema_nested_too_deep_is_refused() -> Result<()> {
    struct Deep(&'static str);
    #[async_trait]
    impl DynTool for Deep {
        fn spec(&self) -> ToolSpec {
            let levels = if self.0 == "input" { 1_000_000 } else { 1 };
            let input_schema = json!({"type": "object", "default": null});
            let mut spec = ToolSpec { name: "deep".into(), description: "".into(), input_schema };
            spec.input_schema["default"] = nested(levels);
            spec
        }
        fn output_schema(&self) -> Value {
            nested(if self.0 == "output" { 1_000_000 } else { 1 })
        }
        async fn invoke(&self, _: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
            Err(ToolError::message("never called"))
        }
    }
    let vm = Arc::new(Vm::new(fixture_limits())?);
    for which in ["input", "output"] {
        let error = common::code_tool(vm.clone(), vec![Arc::new(Deep(which))]).build().err();
        let error = error.expect("refused").to_string();
        let expected = format!("tool `deep` has an {which} schema that nests more than 127");
        ensure!(error.starts_with(&expected), "{error}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn results_a_program_never_read_are_reported() -> Result<()> {
    let trace = Arc::new(Trace::default());
    let tools: Vec<Arc<dyn DynTool>> = vec![Arc::new(FixtureTool { name: "echo", trace })];
    let code = common::code_tool(Arc::new(Vm::new(fixture_limits())?), tools).build()?;
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let source =
        "tools.echo({text:'unread'}); const t=Date.now(); while(Date.now()-t<100){} return 1;";
    let content = code.invoke(json!({"source": source}), Cx::for_test(&harness)).await?;
    let text = shown(&content);
    ensure!(
        text.contains("cancelled 0 unfinished tool calls and discarded 1 unread results"),
        "{text}"
    );
    harness.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_sharing_a_vm_do_not_share_state() -> Result<()> {
    let code = Arc::new(common::code_tool(Arc::new(Vm::new(fixture_limits())?), vec![]).build()?);
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let run = |n: u32| {
        let (code, cx) = (code.clone(), Cx::for_test(&harness));
        let source = format!("globalThis.n = (globalThis.n ?? 0) + {n}; return n;");
        async move { code.invoke(json!({"source": source}), cx).await }
    };
    let (a, b) = tokio::join!(run(3), run(4));
    ensure!(common::body(&a?) == "3" && common::body(&b?) == "4", "runs shared a global");
    harness.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn the_item_limit_is_named_when_reached() -> Result<()> {
    let vm = Vm::new(VmLimits { max_blocks: 4, max_images: 4, ..fixture_limits() })?;
    let code = common::code_tool(Arc::new(vm), vec![]).build()?;
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let source = "try { for (let i = 0; i < 10; i++) console.log(i); } catch (e) { exit(); }";
    let error = code.invoke(json!({"source": source}), Cx::for_test(&harness)).await;
    harness.shutdown().await;
    ensure!(error.is_ok(), "{:?}", error.err());
    let source = "for (let i = 0; i < 10; i++) console.log(i);";
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let error = code.invoke(json!({"source": source}), Cx::for_test(&harness)).await;
    harness.shutdown().await;
    let text = error.err().map(|e| e.to_string()).unwrap_or_default();
    ensure!(
        text.contains("the output has as many items as it may (4)"),
        "the item limit was misnamed: {text}"
    );
    Ok(())
}

#[tokio::test]
async fn positions_on_the_first_line_count_from_the_start_of_the_program() -> Result<()> {
    let code = common::code_tool(Arc::new(Vm::new(fixture_limits())?), vec![]).build()?;
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let mut errors = Vec::new();
    for source in [
        "null.x;",
        "let n = null; n.x;",
        "\nlet n = null; n.x;",
        "const a = 1; const a = 2;",
        "\nconst a = 1; const a = 2;",
    ] {
        let error = code.invoke(json!({"source": source}), Cx::for_test(&harness)).await;
        let text = error.err().map(|e| e.to_string()).unwrap_or_default();
        errors.push(text.split_once("Script error:\n").map(|(_, e)| e.to_string()).unwrap_or(text));
    }
    harness.shutdown().await;
    ensure!(errors[0].contains("(eval_script:1:1)"), "{}", errors[0]);
    for pair in [&errors[1..3], &errors[3..5]] {
        ensure!(
            pair[0].contains("eval_script:1:") && pair[0].replace(":1:", ":2:") == pair[1],
            "the first line is placed differently: {} and {}",
            pair[0],
            pair[1]
        );
    }
    Ok(())
}

/// Returns the value it was built with, or fails with it when the input says so, and keeps every
/// input it gets.
struct Echoes {
    value: Value,
    inputs: Mutex<Vec<Value>>,
}

#[async_trait]
impl DynTool for Echoes {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echoes".into(),
            description: "Return a value, or take one".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn output_schema(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "integer", "format": "uint64"}}})
    }

    async fn invoke(&self, input: Value, _: Cx) -> harness_core::Result<ToolValue, ToolError> {
        let fails = input.get("fail").is_some();
        self.inputs.lock().unwrap().push(input);
        let value = ToolValue::Json(self.value.clone());
        if fails { Err(ToolError::Failed(value)) } else { Ok(value) }
    }
}

/// Runs `source` with a tool that returns `value`. Returns its output or error, and the inputs the
/// tool got.
async fn echoed(value: Value, source: &str) -> (Result<String, String>, Vec<Value>) {
    let harness = Harness::builder(Arc::new(NoopJournal)).build();
    let vm = Arc::new(Vm::new(VmLimits::default()).unwrap());
    let tool = Arc::new(Echoes { value, inputs: Mutex::default() });
    let code = common::code_tool(vm, vec![tool.clone()]).build().unwrap();
    let result = code.invoke(json!({ "source": source }), Cx::for_test(&harness)).await;
    harness.shutdown().await;
    let inputs = std::mem::take(&mut *tool.inputs.lock().unwrap());
    let result = result.map(|value| common::body(&value));
    (result.map_err(|error| error.to_string()), inputs)
}

/// JavaScript cuts strings between UTF-16 units, so cutting text to a length can halve an emoji.
#[tokio::test]
async fn text_cut_inside_an_emoji_is_still_added_to_the_output() {
    let cut = "'ab\u{1F600}cd'.slice(0, 3)";
    for (source, expected) in [
        (format!("text({cut});"), "ab\u{FFFD}"),
        (format!("console.log({cut});"), "ab\u{FFFD}"),
        (format!("return {cut};"), "ab\u{FFFD}"),
        (format!("return {{summary: {cut}}};"), "{\"summary\":\"ab\u{FFFD}\"}"),
        (format!("return {{[{cut}]: 1}};"), "{\"ab\u{FFFD}\":1}"),
        // The low half, and halves in the wrong order.
        ("return '\u{1F600}'.slice(1) + '\u{1F600}'.slice(0, 1);".into(), "\u{FFFD}\u{FFFD}"),
        // Text that only looks like an escape, whole pairs, and an escape after a backslash.
        (
            "return {t: '\\\\ud83d \u{1F600}' + '\\\\' + '\\ud83d'};".into(),
            "{\"t\":\"\\\\ud83d \u{1F600}\\\\\u{FFFD}\"}",
        ),
    ] {
        let (result, _) = echoed(json!(null), &source).await;
        let output = result.unwrap_or_else(|error| panic!("{source}: {error}"));
        assert!(output.contains(expected), "{source}: {output}");
    }
    for source in [format!("throw new Error({cut});"), format!("throw {cut};")] {
        let (result, _) = echoed(json!(null), &source).await;
        let error = result.unwrap_err();
        assert!(error.contains("ab\u{FFFD}"), "{source}: {error}");
    }
    let (result, _) = echoed(json!(null), &format!("await callTool({cut}, {{}});")).await;
    let error = result.unwrap_err();
    assert!(error.contains("unknown tool: ab"), "{error}");
}

#[tokio::test]
async fn text_cut_inside_an_emoji_is_still_an_argument() {
    let source = "await tools.echoes({text: 'ab\u{1F600}cd'.slice(0, 3)}); return 'done';";
    let (result, inputs) = echoed(json!(null), source).await;
    result.unwrap();
    assert_eq!(inputs, [json!({"text": "ab\u{FFFD}"})]);
}

#[tokio::test]
async fn an_id_from_one_call_is_the_same_id_in_the_next() {
    let ids = [json!(9_007_199_254_740_993_u64), json!(u64::MAX), json!(i64::MIN)];
    for id in ids {
        let value = json!({"id": id, "all": [{"id": id}], "near": 1.5, "far": 1e300, "n": 7});
        let source = "const {id, all, near, far, n} = await tools.echoes({});
            const failed = await tools.echoes({fail: 1}).catch(e => e.value);
            await tools.echoes({id, all, failed: failed.id});
            text(id); console.log({id}); text(JSON.stringify([id]));
            return [typeof id, typeof near, typeof far, typeof n, id];";
        let (result, inputs) = echoed(value, source).await;
        let output = result.unwrap_or_else(|error| panic!("{id}: {error}"));
        assert_eq!(inputs[2], json!({"id": id, "all": [{"id": id}], "failed": id}));
        for shown in [
            format!("\n{id}\n"),
            format!("{{\"id\":{id}}}"),
            format!("[{id}]"),
            format!(r#"["bigint","number","number","number",{id}]"#),
        ] {
            assert!(output.contains(&shown), "{id}: {output}");
        }
    }
    let safe = json!({"id": 9_007_199_254_740_991_u64, "least": -9_007_199_254_740_991_i64});
    let (result, _) =
        echoed(safe, "const r = await tools.echoes({}); return typeof r.id + typeof r.least;")
            .await;
    assert!(result.unwrap().contains("numbernumber"));
}

#[tokio::test]
async fn an_integer_that_would_be_rounded_is_refused_loudly() {
    let id = json!({"id": 9_007_199_254_740_993_u64});
    for (source, expected) in [
        ("const {id} = await tools.echoes({}); return id + 1;", "TypeError"),
        ("await tools.echoes({id: 2n ** 64n});", "18446744073709551616 is not a 64-bit integer"),
        ("await tools.echoes({id: -(2n ** 63n) - 1n});", "is not a 64-bit integer"),
    ] {
        let (result, inputs) = echoed(id.clone(), source).await;
        let error = result.unwrap_err();
        assert!(error.contains(expected), "{source}: {error}");
        assert!(inputs.iter().all(|input| input.get("id").is_none()), "{inputs:?}");
    }
}
