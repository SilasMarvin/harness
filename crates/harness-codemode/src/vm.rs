mod bridge;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Text;
use serde_json::Value;
use serde_json::json;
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

use crate::Limits;
use crate::output::OutputBudget;
use crate::output::bounded_message;
use crate::output::validated_image;

struct HostState {
    cx: Cx,
    allowed: Vec<String>,
    limits: StoreLimits,
    calls: u32,
    deadline: Instant,
    config: Limits,
    fatal: Option<Error>,
    pending: FuturesUnordered<BoxFuture<'static, Completion>>,
    ready: VecDeque<Vec<u8>>,
    argument_bytes: usize,
    ready_bytes: usize,
    stats: Arc<ExecutionStats>,
}
struct Completion {
    id: u32,
    argument_bytes: usize,
    result: harness_core::Result<Content>,
}
#[derive(Default)]
pub(super) struct ExecutionStats {
    pub(super) cancelled: AtomicUsize,
    pub(super) discarded: AtomicUsize,
}
impl Drop for HostState {
    fn drop(&mut self) {
        self.stats.cancelled.fetch_add(self.pending.len(), Ordering::SeqCst);
        self.stats.discarded.fetch_add(self.ready.len(), Ordering::SeqCst);
    }
}
/// A compiled and linked guest module, shared across calls with independent runtime state.
pub struct Vm {
    instance: InstancePre<HostState>,
    pub(super) limits: Limits,
}

pub(super) struct ExecutionLimits {
    pub(super) timeout: Duration,
    pub(super) qjs_memory: usize,
    pub(super) wasm_memory: usize,
    pub(super) output_cap: usize,
}

impl Vm {
    /// Read and compile a guest artifact during synchronous application setup.
    pub fn new(path: &str) -> Result<Self> {
        Self::from_bytes(&std::fs::read(path)?)
    }
    /// Compile and validate an explicitly supplied portable guest artifact. Initialize outside
    /// the async execution path; compilation is synchronous setup and does not run guest code.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Self::from_bytes_with_limits(bytes, Limits::default())
    }
    /// Validate one startup policy and compile an explicitly supplied guest.
    pub fn from_bytes_with_limits(bytes: &[u8], limits: Limits) -> Result<Self> {
        limits.validate()?;
        let mut config = Config::new();
        config.consume_fuel(true).max_wasm_stack(limits.wasm_stack);
        let engine = Engine::new(&config)?;
        let module = Module::new(&engine, bytes)?;
        let mut linker = Linker::new(&engine);
        linker.func_wrap("env", "__rquickjs_host_now_us", || -> f64 {
            harness_core::now_millis() as f64 * 1000.0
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
        Ok(Self { instance, limits })
    }
    pub(super) async fn execute(
        &self,
        code: &str,
        names: &[String],
        cx: Cx,
        limits: ExecutionLimits,
        stats: Arc<ExecutionStats>,
    ) -> Result<Content> {
        let ExecutionLimits { timeout, qjs_memory, wasm_memory, output_cap } = limits;
        ensure!(code.len() <= self.limits.source_bytes, "code exceeds input bound");
        let code = json!({"source":code,"names":names,"bridge_bytes":self.limits.bridge_bytes,
            "diagnostic_bytes":self.limits.diagnostic_bytes,"qjs_stack":self.limits.qjs_stack,"max_blocks":self.limits.max_blocks,
            "max_images":self.limits.max_images,"max_jobs":self.limits.max_jobs})
        .to_string();
        ensure!(code.len() <= i32::MAX as usize, "guest payload exceeds ABI bound");
        let deadline =
            Instant::now().checked_add(timeout).ok_or_else(|| anyhow!("deadline overflow"))?;
        let mut store = Store::new(
            self.instance.module().engine(),
            HostState {
                cx,
                allowed: names.to_vec(),
                limits: StoreLimitsBuilder::new()
                    .memory_size(wasm_memory)
                    .instances(1)
                    .memories(1)
                    .tables(1)
                    .trap_on_grow_failure(true)
                    .build(),
                calls: 0,
                deadline,
                config: self.limits.clone(),
                fatal: None,
                pending: FuturesUnordered::new(),
                ready: VecDeque::new(),
                argument_bytes: 0,
                ready_bytes: 0,
                stats,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(self.limits.fuel)?;
        store.fuel_async_yield_interval(Some(self.limits.fuel_yield))?;
        let instance = self.instance.instantiate_async(&mut store).await?;
        let mem = instance.get_memory(&mut store, "memory").ok_or_else(|| anyhow!("no memory"))?;
        let allocate = instance.get_typed_func::<i32, i32>(&mut store, "allocate")?;
        let release = instance.get_typed_func::<(i32, i32), ()>(&mut store, "release")?;
        let run = instance.get_typed_func::<(i32, i32, i32, i32), i64>(&mut store, "run_v1")?;
        let ptr = allocate.call_async(&mut store, code.len() as i32).await?;
        mem.write(&mut store, ptr as usize, code.as_bytes())?;
        let packed = match run
            .call_async(&mut store, (ptr, code.len() as i32, qjs_memory as i32, output_cap as i32))
            .await
        {
            Ok(value) => value as u64,
            Err(error) => {
                if let Some(fatal) = store.data_mut().fatal.take() {
                    return Err(fatal.into());
                }
                return Err(error.into());
            }
        };
        let out_ptr = (packed >> 32) as u32;
        let len = packed as u32;
        ensure!(
            len as usize <= self.limits.envelope_bytes(output_cap)?,
            "guest envelope too large"
        );
        let mut output = vec![0u8; len as usize];
        mem.read(&store, out_ptr as usize, &mut output)?;
        release.call_async(&mut store, (ptr, code.len() as i32)).await?;
        release.call_async(&mut store, (out_ptr as i32, len as i32)).await?;
        let envelope: Value = serde_json::from_slice(&output)?;
        if envelope["ok"] != true {
            let error = envelope["error"].as_str().unwrap_or("invalid guest error");
            let diagnostic =
                bounded_message(format_args!("guest: {error}"), self.limits.diagnostic_bytes)
                    .unwrap_or_else(|_| "guest diagnostic exceeds bound".into());
            bail!("{diagnostic}");
        }
        let value: Value = serde_json::from_str(
            envelope["result"].as_str().ok_or_else(|| anyhow!("bad guest result"))?,
        )?;
        let items = value.as_array().ok_or_else(|| anyhow!("missing output items"))?;
        ensure!(items.len() <= self.limits.max_blocks, "output item count exceeds bound");
        let mut content = Vec::new();
        let mut budget = OutputBudget::new(output_cap, &self.limits);
        for item in items {
            match item["type"].as_str() {
                Some("text") => {
                    let block = Text {
                        text: item["text"]
                            .as_str()
                            .ok_or_else(|| anyhow!("invalid text item"))?
                            .into(),
                    };
                    budget.append(&mut content, &block)?;
                }
                Some("json") => {
                    ensure!(
                        item.as_object().is_some_and(|fields| fields.len() == 2),
                        "invalid JSON item"
                    );
                    let block = harness_core::Json {
                        value: item
                            .get("value")
                            .ok_or_else(|| anyhow!("missing JSON value"))?
                            .clone(),
                    };
                    budget.append(&mut content, &block)?;
                }
                Some("image") => {
                    let block = validated_image(item, &self.limits)?;
                    budget.append(&mut content, &block)?;
                }
                _ => bail!("unknown output item"),
            }
        }
        budget.finish()?;
        Ok(content)
    }
}
