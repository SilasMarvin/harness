mod bridge;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Part;
use harness_core::ToolError;
use harness_core::ToolSet;
use harness_core::ToolValue;
use serde_json::Value;
use serde_json::json;
use tokio::task::JoinSet;
use wasmtime::Config;
use wasmtime::Engine;
use wasmtime::ExternType;
use wasmtime::FuncType;
use wasmtime::InstancePre;
use wasmtime::Linker;
use wasmtime::Module;
use wasmtime::Store;
use wasmtime::StoreLimits;
use wasmtime::StoreLimitsBuilder;
use wasmtime::ValType;

use crate::BuildError;
use crate::VmLimits;
use crate::bounded::truncated;
use crate::declarations::tool_expression;
use crate::output::Output;

/// The QuickJS guest `mise run build-guest` builds from `guest/`.
const GUEST: &[u8] = include_bytes!("../guest.wasm");

/// The stack host functions have when the guest has used all of its own, in bytes.
const HOST_STACK: usize = 1024 * 1024;

struct HostState {
    cx: Cx,
    tools: Arc<ToolSet>,
    allowed: Vec<String>,
    limits: StoreLimits,
    calls: u32,
    config: VmLimits,
    /// The calls whose results the program has not received, owned by [`Vm::run`], which stops
    /// them when the run ends. Only one host call runs at a time, so the lock is never
    /// contended.
    pending: Calls,
    /// The argument bytes of the calls running.
    argument_bytes: usize,
    /// What the program has output so far. [`Vm::run`] shares it, so a run that fails or times
    /// out keeps it.
    output: Arc<Mutex<Output>>,
}

type Calls = Arc<tokio::sync::Mutex<PendingCalls>>;

/// A run's calls whose results the program has not received.
#[derive(Default)]
struct PendingCalls {
    /// Each as its own task, so it makes progress while the program computes.
    running: JoinSet<Completion>,
    /// Those that would take the calls running past [`VmLimits::max_in_flight`] or
    /// [`VmLimits::max_in_flight_bytes`], or were made while another waits, in the order the
    /// program made them.
    waiting: VecDeque<Waiting>,
}

/// A call that has not started. The guest holds its arguments, within its own memory.
struct Waiting {
    id: u32,
    name: String,
    argument_bytes: usize,
}

struct Completion {
    id: u32,
    argument_bytes: usize,
    result: Result<ToolValue, ToolError>,
}

/// The compiled QuickJS guest and its [`VmLimits`], shared by every run. Each run gets a fresh
/// instance, so runs share no state.
pub struct Vm {
    instance: InstancePre<HostState>,
    limits: VmLimits,
}

impl Vm {
    /// Compile the embedded guest with `limits`. Compiling takes a moment, so do it once, during
    /// setup, and share the result.
    pub fn new(limits: VmLimits) -> Result<Self, BuildError> {
        Self::from_guest(GUEST, limits)
    }

    /// Compile a guest built from this crate's `guest/`, checking that it has the imports, exports
    /// and memory the host expects. Runs none of its code.
    pub fn from_guest(bytes: &[u8], limits: VmLimits) -> Result<Self, BuildError> {
        limits.validate()?;
        let instance = compile(bytes, &limits).map_err(|e| BuildError::Guest(format!("{e:#}")))?;
        Ok(Self { instance, limits })
    }

    /// The bounds on every run.
    pub fn limits(&self) -> &VmLimits {
        &self.limits
    }

    /// Run `source` over `tools`, of which the program may call those in `names`, for at most
    /// `timeout`. When the run ends, the tool calls it left running are cancelled, those waiting
    /// to start never do, and the result says how many. A run that fails keeps its output, in a
    /// failed call.
    pub(crate) async fn run(
        &self,
        source: &str,
        names: &[String],
        tools: &Arc<ToolSet>,
        cx: Cx,
        timeout: Duration,
    ) -> Result<Vec<Part>, ToolError> {
        let started = Instant::now();
        let cancel = cx.cancel_token();
        let calls = Calls::default();
        let output = Arc::new(Mutex::new(Output::new(&self.limits)));
        let execute = self.execute(source, names, tools, cx.clone(), calls.clone(), output.clone());
        let failure = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                Err(ToolError::Cancelled(cx.cancel_cause().unwrap_or(CancelCause::Cancelled)))
            }
            result = tokio::time::timeout(timeout, execute) => Ok(match result {
                Err(_) => Some(format!("the program ran past its {} ms timeout", timeout.as_millis())),
                Ok(Err(error)) => Some(format!("{error:#}")),
                Ok(Ok(())) => None,
            }),
        };
        let mut calls = calls.lock().await;
        calls.running.abort_all();
        let waiting = std::mem::take(&mut calls.waiting).len();
        let (mut unread, mut unfinished) = (0, 0);
        while let Some(joined) = calls.running.join_next().await {
            match joined {
                Err(error) if error.is_cancelled() => unfinished += 1,
                _ => unread += 1,
            }
        }
        let failure = failure?;
        let mut output = std::mem::replace(
            &mut *output.lock().expect("no run panics holding its output"),
            Output::new(&self.limits),
        );
        if unfinished + unread + waiting > 0 {
            let mut notice = format!(
                "Code mode: cancelled {unfinished} unfinished tool calls and discarded {unread} \
                 unread results."
            );
            if waiting > 0 {
                notice.push_str(&format!(" {waiting} tool calls waiting to start never ran."));
            }
            output.notice(&notice);
        }
        let error = failure
            .map(|error| truncated(format_args!("{error}"), self.limits.max_diagnostic_bytes));
        let items = output.render(started.elapsed(), error.as_deref());
        match error {
            None => Ok(items),
            Some(_) => Err(ToolError::failed(ToolValue::Parts(items))),
        }
    }

    async fn execute(
        &self,
        code: &str,
        names: &[String],
        tools: &Arc<ToolSet>,
        cx: Cx,
        calls: Calls,
        output: Arc<Mutex<Output>>,
    ) -> anyhow::Result<()> {
        let limits = &self.limits;
        ensure!(
            code.len() <= limits.max_source_bytes,
            "the program exceeds the source limit of {} bytes",
            limits.max_source_bytes
        );
        let expressions: Vec<[String; 2]> =
            names.iter().map(|name| [name.clone(), tool_expression(name)]).collect();
        // The limits the guest names when it refuses a call or output.
        let named = json!({"max_calls":limits.max_calls,"pending_bytes":limits.max_in_flight_bytes,
            "output_bytes":limits.max_output_bytes,"max_images":limits.max_images,
            "image_decoded_bytes":limits.max_image_decoded_bytes,"max_blocks":limits.max_blocks});
        let payload = json!({"source":code,"tools":expressions,"limits":named,
            "bridge_bytes":limits.max_bridge_bytes,"diagnostic_bytes":limits.max_diagnostic_bytes,
            "qjs_stack":limits.max_qjs_stack,"max_jobs":limits.max_jobs})
        .to_string();
        ensure!(payload.len() <= i32::MAX as usize, "guest payload exceeds ABI bound");
        let mut store = Store::new(
            self.instance.module().engine(),
            HostState {
                cx,
                tools: tools.clone(),
                allowed: names.to_vec(),
                limits: StoreLimitsBuilder::new()
                    .memory_size(limits.max_wasm_memory)
                    .instances(1)
                    .memories(1)
                    .tables(1)
                    .trap_on_grow_failure(true)
                    .build(),
                calls: 0,
                config: limits.clone(),
                pending: calls,
                argument_bytes: 0,
                output,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(limits.max_fuel)?;
        store.fuel_async_yield_interval(Some(limits.fuel_yield))?;
        let instance = self.instance.instantiate_async(&mut store).await?;
        let mem = instance.get_memory(&mut store, "memory").ok_or_else(|| anyhow!("no memory"))?;
        let allocate = instance.get_typed_func::<i32, i32>(&mut store, "allocate")?;
        let release = instance.get_typed_func::<(i32, i32), ()>(&mut store, "release")?;
        let run = instance.get_typed_func::<(i32, i32, i32), i64>(&mut store, "run_v3")?;
        let ptr = allocate.call_async(&mut store, payload.len() as i32).await?;
        mem.write(&mut store, ptr as usize, payload.as_bytes())?;
        let args = (ptr, payload.len() as i32, limits.max_qjs_memory as i32);
        let packed = run.call_async(&mut store, args).await.map_err(|error| match error
            .downcast_ref::<wasmtime::Trap>(
        ) {
            Some(trap) => anyhow!("the program stopped: {trap}"),
            None => error.into(),
        })? as u64;
        let out_ptr = (packed >> 32) as u32;
        let len = packed as u32;
        ensure!(
            limits.envelope_bytes().is_some_and(|bound| len as usize <= bound),
            "guest envelope too large"
        );
        let mut output = vec![0u8; len as usize];
        mem.read(&store, out_ptr as usize, &mut output)?;
        release.call_async(&mut store, (ptr, payload.len() as i32)).await?;
        release.call_async(&mut store, (out_ptr as i32, len as i32)).await?;
        let envelope: Value = serde_json::from_slice(&output)?;
        if envelope["ok"] != true {
            bail!("{}", envelope["error"].as_str().unwrap_or("invalid guest error"));
        }
        store.data().output.lock().expect("no run panics holding its output").check()
    }
}

/// Compile and link `bytes`, checking the exports the host calls.
fn compile(bytes: &[u8], limits: &VmLimits) -> anyhow::Result<InstancePre<HostState>> {
    let mut config = Config::new();
    // A trap's cause is what the model needs; its backtrace would run to hundreds of frames.
    config.consume_fuel(true).max_wasm_stack(limits.max_wasm_stack).wasm_backtrace_max_frames(None);
    config.async_stack_size(limits.max_wasm_stack + HOST_STACK);
    let engine = Engine::new(&config)?;
    let module = Module::new(&engine, bytes)?;
    let mut linker = Linker::new(&engine);
    linker.func_wrap("env", "__rquickjs_host_now_us", || -> f64 {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        now.as_micros() as f64
    })?;
    bridge::install(&mut linker)?;
    let instance = linker.instantiate_pre(&module)?;
    for (name, params, results) in [
        ("allocate", &[ValType::I32][..], &[ValType::I32][..]),
        ("release", &[ValType::I32, ValType::I32][..], &[][..]),
        ("run_v3", &[ValType::I32, ValType::I32, ValType::I32][..], &[ValType::I64][..]),
    ] {
        ensure!(
            matches!(module.get_export(name), Some(ExternType::Func(actual))
                if FuncType::eq(&actual, &FuncType::new(&engine, params.iter().cloned(), results.iter().cloned()))),
            "incompatible guest export: {name}"
        );
    }
    ensure!(
        matches!(module.get_export("memory"), Some(ExternType::Memory(memory))
            if !memory.is_64() && !memory.is_shared()),
        "guest requires exported unshared 32-bit memory"
    );
    Ok(instance)
}
