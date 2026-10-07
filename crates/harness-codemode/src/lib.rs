//! A composable JavaScript tool backed by QuickJS in WebAssembly.
//!
//! Construct a [`Vm`] from a matching guest artifact, then give [`CodeTool::new`] the
//! native tool collection to expose through JavaScript. The code tool implements
//! [`Tool`] and can be registered alongside ordinary tools.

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
use async_trait::async_trait;
use base64::Engine as _;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::Image;
use harness_core::OwnedAgents;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolSet;
use harness_core::ToolSpec;
use harness_core::programmatic_value;
use serde_json::Value;
use serde_json::json;
use wasmtime::Caller;
use wasmtime::Config;
use wasmtime::Engine;
use wasmtime::Extern;
use wasmtime::ExternType;
use wasmtime::FuncType;
use wasmtime::InstancePre;
use wasmtime::Linker;
use wasmtime::Memory;
use wasmtime::Module;
use wasmtime::Store;
use wasmtime::StoreLimits;
use wasmtime::StoreLimitsBuilder;
use wasmtime::ValType;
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
struct ExecutionStats {
    cancelled: AtomicUsize,
    discarded: AtomicUsize,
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
    limits: Limits,
}
/// Startup resource policy. Per-call options may only lower these bounds.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Maximum script execution time; owned child cleanup may take longer.
    pub timeout: Duration,
    /// QuickJS heap limit in bytes.
    pub qjs_memory: usize,
    /// WebAssembly linear memory limit in bytes.
    pub wasm_memory: usize,
    /// QuickJS stack limit in bytes.
    pub qjs_stack: usize,
    /// WebAssembly stack limit in bytes.
    pub wasm_stack: usize,
    /// Maximum WebAssembly fuel consumed per call.
    pub fuel: u64,
    /// Fuel interval between cooperative executor yields.
    pub fuel_yield: u64,
    /// Maximum UTF-8 JavaScript source length.
    pub source_bytes: usize,
    /// Maximum serialized native completion size in bytes.
    pub bridge_bytes: usize,
    /// Maximum error diagnostic length in bytes; at least 64.
    pub diagnostic_bytes: usize,
    /// Maximum serialized output size in bytes.
    pub output_bytes: usize,
    /// Maximum decoded bytes per emitted image.
    pub image_decoded_bytes: usize,
    /// Maximum emitted content blocks, including cleanup notices.
    pub max_blocks: usize,
    /// Maximum emitted image blocks.
    pub max_images: usize,
    /// Maximum native calls and retained child-agent leases per invocation.
    pub max_calls: u32,
    /// Maximum outstanding native calls and queued results.
    pub max_pending: usize,
    /// Maximum combined serialized argument and queued-result bytes.
    pub pending_bytes: usize,
    /// Maximum QuickJS Promise jobs executed per invocation.
    pub max_jobs: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(2),
            qjs_memory: 64 * 1024 * 1024,
            wasm_memory: 128 * 1024 * 1024,
            qjs_stack: 256 * 1024,
            wasm_stack: 512 * 1024,
            fuel: 2_000_000_000,
            fuel_yield: 100_000,
            source_bytes: 64 * 1024,
            bridge_bytes: 4 * 1024 * 1024,
            diagnostic_bytes: 4 * 1024,
            output_bytes: 4 * 1024 * 1024,
            image_decoded_bytes: 2 * 1024 * 1024,
            max_blocks: 1024,
            max_images: 32,
            max_calls: 32,
            max_pending: 8,
            pending_bytes: 8 * 1024 * 1024,
            max_jobs: 100_000,
        }
    }
}
impl Limits {
    fn validate(&self) -> Result<()> {
        for size in [
            self.qjs_memory,
            self.wasm_memory,
            self.qjs_stack,
            self.wasm_stack,
            self.source_bytes,
            self.bridge_bytes,
            self.diagnostic_bytes,
            self.output_bytes,
            self.image_decoded_bytes,
            self.max_blocks,
            self.max_images,
            self.max_pending,
            self.pending_bytes,
            self.max_jobs,
        ] {
            ensure!(size > 0 && size <= i32::MAX as usize, "invalid startup limit");
        }
        ensure!(self.diagnostic_bytes >= 64, "diagnostic limit must be at least 64 bytes");
        ensure!(
            self.timeout.as_millis() > 0
                && self.timeout.as_millis() <= usize::MAX as u128
                && Instant::now().checked_add(self.timeout).is_some(),
            "invalid startup deadline"
        );
        ensure!(
            self.fuel > 0 && self.fuel_yield > 0 && self.fuel_yield <= self.fuel,
            "invalid startup fuel"
        );
        ensure!(
            self.max_calls > 0
                && self.max_calls <= i32::MAX as u32
                && self.max_pending <= self.max_calls as usize
                && self.max_images <= self.max_blocks,
            "invalid startup count limits"
        );
        ensure!(
            self.image_encoded_bytes()? + 256 <= self.bridge_bytes,
            "bridge cannot hold the configured image limit"
        );
        self.envelope_bytes(self.output_bytes)?;
        Ok(())
    }
    fn image_encoded_bytes(&self) -> Result<usize> {
        self.image_decoded_bytes
            .checked_add(2)
            .and_then(|n| n.checked_div(3))
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| anyhow!("image limit overflow"))
    }
    fn envelope_bytes(&self, output: usize) -> Result<usize> {
        // JSON string wrapping may escape every byte; bound the envelope before reading it.
        output
            .checked_mul(6)
            .and_then(|n| n.checked_add(256))
            .filter(|n| *n <= i32::MAX as usize)
            .ok_or_else(|| anyhow!("envelope limit overflow"))
    }
}
struct ExecutionLimits {
    timeout: Duration,
    qjs_memory: usize,
    wasm_memory: usize,
    output_cap: usize,
}
fn memory(caller: &mut Caller<'_, HostState>) -> Result<Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| anyhow!("guest memory missing"))
}
fn read(caller: &mut Caller<'_, HostState>, ptr: i32, len: i32, bound: usize) -> Result<String> {
    ensure!(ptr >= 0 && len >= 0 && len as usize <= bound, "invalid or oversized guest input");
    let mut bytes = vec![0u8; len as usize];
    memory(caller)?.read(&*caller, ptr as usize, &mut bytes)?;
    Ok(String::from_utf8(bytes)?)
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
    async fn execute(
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
// Count actual emitted blocks before copying, even if guest helpers were bypassed.
struct OutputBudget {
    bytes: usize,
    blocks: usize,
    images: usize,
    cap: usize,
    max_blocks: usize,
    max_images: usize,
}
impl OutputBudget {
    fn new(cap: usize, limits: &Limits) -> Self {
        Self {
            bytes: 2,
            blocks: 0,
            images: 0,
            cap,
            max_blocks: limits.max_blocks,
            max_images: limits.max_images,
        }
    }
    fn finish(&self) -> Result<()> {
        ensure!(self.bytes <= self.cap, "emitted content exceeds output bound");
        Ok(())
    }
    fn append(&mut self, content: &mut Content, block: &dyn Block) -> Result<()> {
        ensure!(self.blocks < self.max_blocks, "output item count exceeds bound");
        let image = usize::from(block.as_any().is::<Image>());
        ensure!(self.images + image <= self.max_images, "image count exceeds bound");
        let comma = usize::from(self.blocks > 0);
        ensure!(self.bytes + comma <= self.cap, "emitted content exceeds output bound");
        let mut counter = ByteCounter { remaining: self.cap - self.bytes - comma, written: 0 };
        serde_json::to_writer(&mut counter, block)
            .map_err(|_| anyhow!("emitted content exceeds output bound"))?;
        self.bytes += comma + counter.written;
        self.blocks += 1;
        self.images += image;
        content.push(block.clone_box());
        Ok(())
    }
}
struct ByteCounter {
    remaining: usize,
    written: usize,
}
impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::Error::other("output bound"));
        }
        self.remaining -= bytes.len();
        self.written += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    cap: usize,
}
impl std::io::Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.cap.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("bridge bound"));
        }
        let next = self.bytes.len() + bytes.len();
        if self.bytes.capacity() < next {
            self.bytes.reserve_exact(bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl std::fmt::Write for BoundedBuffer {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        std::io::Write::write_all(self, text.as_bytes()).map_err(|_| std::fmt::Error)
    }
}
fn bounded_message(args: std::fmt::Arguments<'_>, cap: usize) -> Result<String> {
    let mut message = BoundedBuffer { bytes: Vec::new(), cap };
    std::fmt::write(&mut message, args)
        .map_err(|_| anyhow!("native error exceeds bridge bound"))?;
    Ok(String::from_utf8(message.bytes)?)
}
fn validated_image(value: &Value, limits: &Limits) -> Result<Image> {
    ensure!(
        value.as_object().is_some_and(|fields| fields.len() == 3) && value["type"] == "image",
        "invalid image tag or fields"
    );
    let media_type = value["media_type"].as_str().ok_or_else(|| anyhow!("invalid image MIME"))?;
    let data = value["data"].as_str().ok_or_else(|| anyhow!("invalid base64 data"))?;
    ensure!(data.len() <= limits.image_encoded_bytes()?, "image encoded bytes exceed bound");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| anyhow!("invalid image base64"))?;
    ensure!(bytes.len() <= limits.image_decoded_bytes, "image decoded bytes exceed bound");
    let matches = match media_type {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    };
    ensure!(matches, "unsupported image MIME or mismatched signature");
    Ok(Image { media_type: media_type.into(), data: data.into() })
}

/// An async JavaScript tool owning its supplied native tools, with a fresh WASM instance per call.
pub struct CodeTool {
    vm: Arc<Vm>,
    name: String,
    tools: Arc<ToolSet>,
    description: String,
    names: Vec<String>,
}
impl CodeTool {
    /// Own one native tool collection and derive its JavaScript declarations.
    /// Only this wrapper needs to be registered on the agent to expose them through JavaScript.
    pub fn new(vm: Arc<Vm>, tools: Vec<Arc<dyn Tool>>) -> Result<Self> {
        let tools = Arc::new(ToolSet::new(tools));
        let names = tools.specs().iter().map(|tool| tool.name.clone()).collect::<Vec<_>>();
        ensure!(
            names.iter().all(|name| !name.is_empty() && name.len() <= 128),
            "invalid native tool name for bridge"
        );
        let unique = names.iter().collect::<std::collections::HashSet<_>>();
        ensure!(unique.len() == names.len(), "duplicate native tool names");
        let description = format!(
            "Execute JavaScript with top-level await. Native tools return Promises; use await, chaining, Promise.all or Promise.allSettled. Use text(value), return value, image(taggedBase64Image). Independent host calls overlap through normal middleware. Top-level settlement cancels unawaited calls and reports discarded work. No Node, filesystem, process, network, timers, or persistent state. Completed host effects survive script errors.\n{}",
            declarations(tools.specs())
        );
        Ok(Self { vm, name: "code".into(), tools, description, names })
    }

    /// Name this wrapper independently of the native tools it contains.
    pub fn with_name(mut self, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        ensure!(!name.is_empty() && name.len() <= 128, "invalid code tool name");
        self.name = name;
        Ok(self)
    }
}
#[async_trait]
impl Tool for CodeTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"properties":{
        "source":{"type":"string","maxLength":self.vm.limits.source_bytes},
        "timeout_ms":{"type":"integer","minimum":1,"maximum":self.vm.limits.timeout.as_millis() as u64},
        "qjs_memory":{"type":"integer","minimum":1,"maximum":self.vm.limits.qjs_memory},
        "wasm_memory":{"type":"integer","minimum":1,"maximum":self.vm.limits.wasm_memory},
        "output_cap":{"type":"integer","minimum":1,"maximum":self.vm.limits.output_bytes}
    },"required":["source"]})
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        if cx.invocation_extension::<CodeExecution>().is_some() {
            return Err(Error::Tool("recursive code entry forbidden".into()));
        }
        let cx = cx.with_tool_scope(self.tools.clone()).with_invocation_extension(CodeExecution);
        let source =
            input["source"].as_str().ok_or_else(|| Error::Tool("missing source".into()))?;
        let number = |key: &str, default: usize, max: usize| -> harness_core::Result<usize> {
            let n = input
                .get(key)
                .map(|v| {
                    v.as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| Error::Tool(format!("invalid {key}")))
                })
                .transpose()?
                .unwrap_or(default);
            if n == 0 || n > max {
                return Err(Error::Tool(format!("invalid {key}")));
            }
            Ok(n)
        };
        let max_timeout = self.vm.limits.timeout.as_millis() as usize;
        let timeout = Duration::from_millis(number("timeout_ms", max_timeout, max_timeout)? as u64);
        let qjs = number("qjs_memory", self.vm.limits.qjs_memory, self.vm.limits.qjs_memory)?;
        let wasm = number("wasm_memory", self.vm.limits.wasm_memory, self.vm.limits.wasm_memory)?;
        let cap = number("output_cap", self.vm.limits.output_bytes, self.vm.limits.output_bytes)?;
        let (cx, owner) = cx.with_owned_agents(self.vm.limits.max_calls as usize);
        let _cancel = CancelOwned(owner.clone());
        let cancel = cx.cancel_token();
        let cause = cx.clone();
        let stats = Arc::new(ExecutionStats::default());
        let mut result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(match cause.cancel_cause() {
                Some(harness_core::CancelCause::ShutDown) => Error::ShutDown,
                _ => Error::Cancelled,
            }),
            result = tokio::time::timeout(timeout, self.vm.execute(
                source, &self.names, cx,
                ExecutionLimits { timeout, qjs_memory: qjs, wasm_memory: wasm, output_cap: cap },
                stats.clone(),
            )) => match result {
                Err(_) => Err(Error::Tool("script deadline".into())),
                Ok(result) => result.map_err(|error| match error.downcast::<Error>() {
                    Ok(error) => error,
                    Err(error) => Error::Tool(bounded_message(format_args!("{error:#}"), self.vm.limits.diagnostic_bytes)
                        .unwrap_or_else(|_| "script diagnostic exceeds bound".into())),
                }),
            }
        };
        for outcome in owner.cancel_and_wait().await {
            if let Err(error @ (Error::Journal(_) | Error::ShutDown)) = outcome
                && !matches!(&result, Err(Error::Cancelled | Error::ShutDown | Error::Journal(_)))
            {
                result = Err(error);
            }
        }
        let cancelled = stats.cancelled.load(Ordering::SeqCst);
        let discarded = stats.discarded.load(Ordering::SeqCst);
        if cancelled != 0 || discarded != 0 {
            let notice = format!(
                "Code mode: cancelled {cancelled} unawaited native calls; discarded {discarded} unawaited native results."
            );
            match &mut result {
                Ok(content) => {
                    let block: Box<dyn Block> = Box::new(Text { text: notice });
                    let mut counter = ByteCounter { remaining: cap, written: 0 };
                    serde_json::to_writer(&mut counter, &content)
                        .map_err(|_| Error::Tool("output exceeds bound".into()))?;
                    let extra =
                        serde_json::to_vec(&block).map_err(|e| Error::Tool(e.to_string()))?;
                    if content.len() >= self.vm.limits.max_blocks
                        || extra.len() + usize::from(!content.is_empty()) > counter.remaining
                    {
                        return Err(Error::Tool(
                            "output including cancellation notice exceeds bound".into(),
                        ));
                    }
                    content.push(block);
                }
                Err(Error::Tool(message)) => {
                    *message = bounded_message(
                        format_args!("{message}; {notice}"),
                        self.vm.limits.diagnostic_bytes,
                    )
                    .unwrap_or_else(|_| {
                        "script diagnostic including cancellation notice exceeds bound".into()
                    });
                }
                Err(_) => {}
            }
        }
        result
    }
}

struct CodeExecution;
struct CancelOwned(OwnedAgents);
impl Drop for CancelOwned {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn schema_type(schema: &Value) -> String {
    if let Some(choices) = schema["anyOf"].as_array() {
        return choices.iter().map(schema_type).collect::<Vec<_>>().join(" | ");
    }
    if let Some(value) = schema.get("const") {
        return value.to_string();
    }
    if let Some(choices) = schema["enum"].as_array() {
        return choices.iter().map(Value::to_string).collect::<Vec<_>>().join(" | ");
    }
    if schema.get("$ref").is_some() || schema.get("allOf").is_some() {
        return "unknown".into();
    }
    match schema["type"].as_str() {
        Some("string") => "string".into(),
        Some("integer" | "number") => "number".into(),
        Some("boolean") => "boolean".into(),
        Some("null") => "null".into(),
        Some("array") => format!("Array<{}>", schema_type(&schema["items"])),
        Some("object") => {
            let Some(properties) = schema["properties"].as_object() else {
                return "Record<string, unknown>".into();
            };
            let fields = properties
                .iter()
                .map(|(name, property)| {
                    let required = schema["required"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|n| n == name));
                    format!(
                        "{}{}{}: {}",
                        property["description"].as_str().map(doc_comment).unwrap_or_default(),
                        serde_json::to_string(name).unwrap_or_default(),
                        if required { "" } else { "?" },
                        schema_type(property)
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            format!("{{ {fields} }}")
        }
        _ => "unknown".into(),
    }
}
/// JavaScript signatures derived from a tool catalog. JSON Schema constraints still apply.
fn declarations(tools: &[ToolSpec]) -> String {
    let mut result = "type NativeImage = { type: \"image\"; media_type: string; data: string };\ndeclare const tools: {\n".to_string();
    for tool in tools {
        let output = tool.output_schema.as_ref().map(schema_type).unwrap_or(
            "unknown /* singleton value or ordered mixed array; no output schema */".into(),
        );
        result.push_str(&format!("  // Input JSON Schema: {}\n", tool.schema));
        if let Some(schema) = &tool.output_schema {
            result.push_str(&format!("  // Output JSON Schema: {schema}\n"));
        }
        result.push_str(&format!(
            "  {}\n  {}(args: {}): Promise<{}>;\n",
            doc_comment(&tool.description),
            serde_json::to_string(&tool.name).unwrap(),
            schema_type(&tool.schema),
            output
        ));
    }
    result.push_str("};\ndeclare function callTool(name: string, args: unknown): Promise<unknown>;\ndeclare function text(value: unknown): void;\ndeclare function image(result: NativeImage): void;\n");
    result
}
fn doc_comment(description: &str) -> String {
    format!(
        "/** {} */ ",
        description.split_whitespace().collect::<Vec<_>>().join(" ").replace("*/", "* /")
    )
}

#[cfg(test)]
mod output_budget_tests {
    use super::*;
    #[test]
    fn declarations_retain_tool_and_nested_property_documentation() {
        struct Documented;
        #[async_trait]
        impl Tool for Documented {
            fn name(&self) -> &str {
                "documented"
            }
            fn description(&self) -> &str {
                "Look up a local fixture. */ Safe comment"
            }
            fn schema(&self) -> Value {
                json!({"type":"object","required":["query"],"properties":{"query":{"type":"object","description":"Query options","properties":{"label":{"type":"string","description":"The fixture label"}}}}})
            }
            fn output_schema(&self) -> Option<Value> {
                Some(json!({"type":"array","items":{"type":"integer"}}))
            }
            async fn call(&self, _: Value, _: Cx) -> harness_core::Result<Content> {
                unreachable!()
            }
        }
        let tools = ToolSet::new(vec![Arc::new(Documented)]);
        let actual = declarations(tools.specs());
        assert!(actual.contains("Look up a local fixture. * / Safe comment"));
        assert!(actual.contains("/** Query options */"));
        assert!(actual.contains("/** The fixture label */"));
        assert!(actual.contains("Promise<Array<number>>"));
    }

    #[test]
    fn empty_content_still_counts_array_delimiters() {
        assert!(OutputBudget::new(1, &Limits::default()).finish().is_err());
        OutputBudget::new(2, &Limits::default()).finish().unwrap();
    }
    #[test]
    fn expanded_blocks_cannot_exceed_host_item_limit() {
        let mut out = Vec::new();
        let mut budget = OutputBudget::new(65536, &Limits::default());
        let block = Text { text: String::new() };
        for _ in 0..1024 {
            budget.append(&mut out, &block).unwrap();
        }
        assert!(budget.append(&mut out, &block).unwrap_err().to_string().contains("item count"));
        assert_eq!(out.len(), 1024);
    }
    #[test]
    fn serialized_byte_bound_is_exact_and_checked_before_copying() {
        let block = Text { text: "\n文".into() };
        let cap = serde_json::to_vec(&vec![&block as &dyn Block]).unwrap().len();
        let mut out = Vec::new();
        OutputBudget::new(cap, &Limits::default()).append(&mut out, &block).unwrap();
        assert_eq!(serde_json::to_vec(&out).unwrap().len(), cap);
        let mut out = Vec::new();
        assert!(OutputBudget::new(cap - 1, &Limits::default()).append(&mut out, &block).is_err());
        assert!(out.is_empty());
    }
    #[test]
    fn native_error_formatting_is_bounded() {
        let oversized = Error::Tool("x".repeat(100_000));
        assert!(bounded_message(format_args!("{oversized}"), 64).is_err());
        let ordinary = Error::Tool("fixture failed".into());
        assert_eq!(bounded_message(format_args!("{ordinary}"), 64).unwrap(), ordinary.to_string());
        let mut buffer = BoundedBuffer { bytes: Vec::new(), cap: 8 };
        assert!(std::fmt::write(&mut buffer, format_args!("{oversized}")).is_err());
        assert!(buffer.bytes.len() <= 8 && buffer.bytes.capacity() <= 8);
    }
    #[test]
    fn startup_limits_are_checked_before_module_compilation() {
        let invalid = Limits { max_images: 1025, ..Default::default() };
        assert!(
            Vm::from_bytes_with_limits(b"not a module", invalid)
                .err()
                .unwrap()
                .to_string()
                .contains("startup count")
        );
        for cap in [1, 63] {
            let invalid = Limits { diagnostic_bytes: cap, ..Default::default() };
            assert!(invalid.validate().unwrap_err().to_string().contains("at least 64"));
        }
        Limits { diagnostic_bytes: 64, ..Default::default() }.validate().unwrap();
        let fallback = bounded_message(format_args!("{}", "x".repeat(65)), 64)
            .unwrap_or_else(|_| "host bridge error exceeds diagnostic bound".into());
        assert!(fallback.len() <= 64);
        let invalid = Limits { bridge_bytes: 1, ..Default::default() };
        assert!(invalid.validate().unwrap_err().to_string().contains("bridge"));
    }
}
