mod bridge;

use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use harness_core::CancelCause;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Text;
use harness_core::ToolSet;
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

use crate::Error;
use crate::Limits;
use crate::bounded::truncated;
use crate::output::OutputBudget;
use crate::output::validated_image;

/// The QuickJS guest `mise run build-guest` builds from `guests/codemode`.
const GUEST: &[u8] = include_bytes!("../guest.wasm");

struct HostState {
    cx: Cx,
    tools: Arc<ToolSet>,
    allowed: Vec<String>,
    limits: StoreLimits,
    calls: u32,
    config: Limits,
    /// Tool calls in flight, owned by [`Vm::run`], which stops them when the run ends. Each runs
    /// as its own task, so it makes progress while the program computes. Only one host call runs
    /// at a time, so the lock is never contended.
    pending: Calls,
    argument_bytes: usize,
}

type Calls = Arc<tokio::sync::Mutex<JoinSet<Completion>>>;

struct Completion {
    id: u32,
    argument_bytes: usize,
    result: harness_core::Result<Content>,
}

/// The compiled QuickJS guest and its [`Limits`], shared by every run. Each run gets a fresh
/// instance, so runs share no state.
pub struct Vm {
    instance: InstancePre<HostState>,
    limits: Limits,
}

impl Vm {
    /// Compile the embedded guest with the default [`Limits`]. Compiling takes a moment, so do it
    /// once, during setup, and share the result.
    pub fn new() -> Result<Self, Error> {
        Self::with_limits(Limits::default())
    }

    /// Compile the embedded guest with `limits`.
    pub fn with_limits(limits: Limits) -> Result<Self, Error> {
        Self::from_guest(GUEST, limits)
    }

    /// Compile a guest built from `guests/codemode`, checking that it has the imports, exports
    /// and memory the host expects. Runs none of its code.
    pub fn from_guest(bytes: &[u8], limits: Limits) -> Result<Self, Error> {
        limits.validate()?;
        let instance = compile(bytes, &limits).map_err(|e| Error::Guest(format!("{e:#}")))?;
        Ok(Self { instance, limits })
    }

    /// The bounds on every run.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Run `source` over `tools`, of which the program may call those in `names`, for at most
    /// `timeout`. When the run ends, the tool calls it left running are cancelled and the result
    /// says how many.
    pub(crate) async fn run(
        &self,
        source: &str,
        names: &[String],
        tools: &Arc<ToolSet>,
        cx: Cx,
        timeout: Duration,
    ) -> harness_core::Result<Content> {
        let cancel = cx.cancel_token();
        let calls = Calls::default();
        let execute = self.execute(source, names, tools, cx.clone(), calls.clone());
        let mut result = tokio::select! {
            biased;
            _ = cancel.cancelled() => match cx.cancel_cause() {
                Some(CancelCause::ShutDown) => Err(harness_core::Error::ShutDown),
                _ => Err(harness_core::Error::Cancelled),
            },
            result = tokio::time::timeout(timeout, execute) => match result {
                Err(_) => Err(self.error(format_args!(
                    "the program ran past its {} ms timeout",
                    timeout.as_millis()
                ))),
                Ok(result) => result.map_err(|error| self.error(format_args!("{error:#}"))),
            },
        };
        let mut calls = calls.lock().await;
        calls.abort_all();
        let (mut unread, mut unfinished) = (0, 0);
        while let Some(joined) = calls.join_next().await {
            match joined {
                Err(error) if error.is_cancelled() => unfinished += 1,
                _ => unread += 1,
            }
        }
        if unfinished + unread > 0 {
            let notice = format!(
                "Code mode: cancelled {unfinished} unfinished tool calls and discarded {unread} \
                 unread results."
            );
            match &mut result {
                // The notice is a short, fixed sentence, so the output limits leave it out rather
                // than make a run that filled them fail.
                Ok(content) => content.push(Box::new(Text { text: notice })),
                Err(harness_core::Error::Tool(message)) => {
                    *message = truncated(
                        format_args!("{message}; {notice}"),
                        self.limits.diagnostic_bytes,
                    );
                }
                Err(_) => {}
            }
        }
        result
    }

    fn error(&self, message: std::fmt::Arguments<'_>) -> harness_core::Error {
        harness_core::Error::Tool(truncated(message, self.limits.diagnostic_bytes))
    }

    async fn execute(
        &self,
        code: &str,
        names: &[String],
        tools: &Arc<ToolSet>,
        cx: Cx,
        calls: Calls,
    ) -> anyhow::Result<Content> {
        let limits = &self.limits;
        ensure!(code.len() <= limits.source_bytes, "the program exceeds the source limit");
        let payload = json!({"source":code,"names":names,"bridge_bytes":limits.bridge_bytes,
            "diagnostic_bytes":limits.diagnostic_bytes,"qjs_stack":limits.qjs_stack,
            "max_blocks":limits.max_blocks,"max_images":limits.max_images,"max_jobs":limits.max_jobs})
        .to_string();
        ensure!(payload.len() <= i32::MAX as usize, "guest payload exceeds ABI bound");
        let mut store = Store::new(
            self.instance.module().engine(),
            HostState {
                cx,
                tools: tools.clone(),
                allowed: names.to_vec(),
                limits: StoreLimitsBuilder::new()
                    .memory_size(limits.wasm_memory)
                    .instances(1)
                    .memories(1)
                    .tables(1)
                    .trap_on_grow_failure(true)
                    .build(),
                calls: 0,
                config: limits.clone(),
                pending: calls,
                argument_bytes: 0,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(limits.fuel)?;
        store.fuel_async_yield_interval(Some(limits.fuel_yield))?;
        let instance = self.instance.instantiate_async(&mut store).await?;
        let mem = instance.get_memory(&mut store, "memory").ok_or_else(|| anyhow!("no memory"))?;
        let allocate = instance.get_typed_func::<i32, i32>(&mut store, "allocate")?;
        let release = instance.get_typed_func::<(i32, i32), ()>(&mut store, "release")?;
        let run = instance.get_typed_func::<(i32, i32, i32, i32), i64>(&mut store, "run_v1")?;
        let ptr = allocate.call_async(&mut store, payload.len() as i32).await?;
        mem.write(&mut store, ptr as usize, payload.as_bytes())?;
        let args =
            (ptr, payload.len() as i32, limits.qjs_memory as i32, limits.output_bytes as i32);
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
        let value: Value = serde_json::from_str(
            envelope["result"].as_str().ok_or_else(|| anyhow!("bad guest result"))?,
        )?;
        let items = value.as_array().ok_or_else(|| anyhow!("missing output items"))?;
        ensure!(items.len() <= limits.max_blocks, "output item count exceeds bound");
        let mut content = Vec::new();
        let mut budget = OutputBudget::new(limits.output_bytes, limits);
        for item in items {
            match item["type"].as_str() {
                Some("text") => {
                    let text = item["text"].as_str().ok_or_else(|| anyhow!("invalid text item"))?;
                    budget.append(&mut content, &Text { text: text.into() })?;
                }
                Some("json") => {
                    ensure!(
                        item.as_object().is_some_and(|fields| fields.len() == 2),
                        "invalid JSON item"
                    );
                    let value =
                        item.get("value").ok_or_else(|| anyhow!("missing JSON value"))?.clone();
                    budget.append(&mut content, &harness_core::Json { value })?;
                }
                Some("image") => {
                    let block = validated_image(item, limits)?;
                    budget.append(&mut content, &block)?;
                }
                _ => bail!("unknown output item"),
            }
        }
        budget.finish()?;
        Ok(content)
    }
}

/// Compile and link `bytes`, checking the exports the host calls.
fn compile(bytes: &[u8], limits: &Limits) -> anyhow::Result<InstancePre<HostState>> {
    let mut config = Config::new();
    // A trap's cause is what the model needs; its backtrace would run to hundreds of frames.
    config.consume_fuel(true).max_wasm_stack(limits.wasm_stack).wasm_backtrace(false);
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
        (
            "run_v1",
            &[ValType::I32, ValType::I32, ValType::I32, ValType::I32][..],
            &[ValType::I64][..],
        ),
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
