//! A tool for harness-core that runs model-written JavaScript over other tools, in QuickJS on
//! WebAssembly.
//!
//! [`CodeTool`] runs a JavaScript program the model writes. The tools it was built with are async
//! functions in that program, so one call can run many tools, concurrently, and combine their
//! results before any of it reaches the model. Build one [`Vm`] during setup and share it; each
//! call runs in a fresh instance of it. Here `scripted` stands in for a provider, replaying the
//! replies it is given so the example runs offline:
//!
//! ```
//! use std::num::NonZeroUsize;
//! use std::sync::Arc;
//!
//! use harness_codemode::CodeTool;
//! use harness_codemode::Vm;
//! use harness_codemode::VmLimits;
//! use harness_core::Agent;
//! use harness_core::Cx;
//! use harness_core::Harness;
//! use harness_core::NoopJournal;
//! use harness_core::Tool;
//! use harness_core::ToolError;
//! use harness_policies::Chat;
//! use harness_policies::OnMaxTokens;
//! use harness_policies::OnRefused;
//! use harness_policies::Turns;
//! use schemars::JsonSchema;
//! use serde::Deserialize;
//! use serde::Serialize;
//! use serde_json::json;
//! # use futures::stream::BoxStream;
//! # use harness_core::{Block, ModelRequest, Provider, ProviderEvent, StopReason, Text, ToolUse};
//! # struct Scripted(std::sync::Mutex<std::collections::VecDeque<ProviderEvent>>);
//! # impl Provider for Scripted {
//! #     fn model(&self) -> &str {
//! #         "scripted"
//! #     }
//! #     fn complete(&self, _: ModelRequest) -> BoxStream<'static, ProviderEvent> {
//! #         let reply = self.0.lock().unwrap().pop_front().expect("a scripted reply");
//! #         Box::pin(futures::stream::iter([reply]))
//! #     }
//! # }
//! # fn scripted(replies: impl IntoIterator<Item = ProviderEvent>) -> Arc<Scripted> {
//! #     Arc::new(Scripted(std::sync::Mutex::new(replies.into_iter().collect())))
//! # }
//! # fn reply(block: impl Into<Block>, stop: StopReason) -> ProviderEvent {
//! #     ProviderEvent::Done { content: vec![block.into()], stop, usage: Default::default() }
//! # }
//! # fn text(text: &str) -> ProviderEvent {
//! #     reply(Text { text: text.into() }, StopReason::EndTurn)
//! # }
//! # fn tool_use(id: &str, name: &str, input: serde_json::Value) -> ProviderEvent {
//! #     reply(ToolUse { id: id.into(), name: name.into(), input }, StopReason::ToolUse)
//! # }
//!
//! #[derive(Deserialize, JsonSchema)]
//! struct Customer {
//!     /// The customer's id.
//!     id: u32,
//! }
//!
//! #[derive(Serialize, JsonSchema)]
//! struct Orders {
//!     /// How many orders the customer has placed.
//!     count: u32,
//! }
//!
//! struct ListOrders;
//!
//! impl Tool for ListOrders {
//!     type Input = Customer;
//!     type Output = Orders;
//!
//!     fn name(&self) -> &str {
//!         "list_orders"
//!     }
//!
//!     fn description(&self) -> &str {
//!         "Count a customer's orders."
//!     }
//!
//!     async fn call(&self, input: Customer, _cx: Cx) -> Result<Orders, ToolError> {
//!         Ok(Orders { count: input.id % 5 })
//!     }
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let vm = Arc::new(Vm::new(VmLimits::default())?);
//! let code = CodeTool::builder(vm).tool(Arc::new(ListOrders)).build()?;
//!
//! // The model's program counts three customers' orders with three concurrent calls.
//! let program = "const counts = await Promise.all([1, 2, 3].map(id => tools.list_orders({id})));
//!                return counts.reduce((sum, orders) => sum + orders.count, 0);";
//! let provider = scripted([
//!     tool_use("call-1", "code", json!({ "source": program })),
//!     text("They have 6 orders."),
//! ]);
//! let turns = Turns {
//!     on_max_tokens: OnMaxTokens::Fail,
//!     max_turns: None,
//!     on_refused: OnRefused::Fail,
//!     max_tool_concurrency: NonZeroUsize::new(4).unwrap(),
//! };
//! let agent = Agent::new(provider, Arc::new(Chat::new(turns))).tool(Arc::new(code));
//!
//! let harness = Harness::builder(Arc::new(NoopJournal)).build();
//! let handle = harness.spawn(agent).prompt("How many orders do 1, 2 and 3 have?").execute().await?;
//! assert_eq!(handle.join().await?.text(), "They have 6 orders.");
//! harness.shutdown().await;
//! # Ok(())
//! # }
//! ```
//!
//! The `composition` example runs a fuller version offline and prints what the model was told
//! and what it got back: `cargo run -p harness-codemode --example composition`.
//!
//! # What the model sees
//!
//! Only the code tool needs registering. The tools it holds are described to the model in its
//! description, after the limits of a run, one section each, titled as the program calls the tool
//! (`tools.name`), with the tool's description and a TypeScript declaration of its input and output
//! schemas. Property descriptions and constraints such as bounds become `//` comments above the
//! properties, and the descriptions of a union's members, such as an enum's variants, comments
//! above the members. For a typed tool, those descriptions are the doc comments on its input and
//! output types' fields and variants, so write them for the model. Register ordinary tools beside
//! it, or several code tools over different tools with [`CodeToolBuilder::name`].
//!
//! [`CodeToolBuilder::tool`] adds any tool, as [`Agent::tool`](harness_core::Agent::tool) does. A
//! code tool runs only when the model calls it: one given to `tool` is declared like any other,
//! but a program that calls it gets an error.
//!
//! # Running a program
//!
//! The program is the body of an async function, so its own declarations, even of `tools` or
//! `text`, shadow the globals. `tools.name(args)` and `callTool(name, args)` return Promises;
//! top-level `await`, `Promise.all` and `Promise.allSettled` work. A call without arguments passes
//! `{}`, and a tool whose input schema takes `{}` declares its arguments optional. Each call runs
//! through the agent's tool chain with [`Cx::invoke_tool`](harness_core::Cx::invoke_tool), so tool
//! middleware such as `SchemaValidation` or a gate that refuses calls applies, and it is not added
//! to the history. Subscribers see each call's `ToolCallStarted` and `ToolCallCompleted`, with
//! origin `ToolCallOrigin::Invoked` naming the code tool's call as its parent. Each call runs as
//! its own task, so it progresses while the program computes.
//!
//! A tool's error, including a cancelled sub-agent's, rejects that call's Promise with an `Error`
//! made where the program made the call, so its stack points at the program's line. Its message
//! is `tools.name failed: ` and why, its `tool` the tool's name, and its `value` the tool's
//! failure value when there is room for it; the program decides what to do with it. A thrown value
//! that is not an `Error` is described as `text()` would add it: a string as itself, anything else
//! as JSON.
//!
//! A tool's result reaches the program as the value its output schema describes
//! ([`ToolValue::to_json`](harness_core::ToolValue::to_json)): JSON as itself, an image as
//! `{type: "image", media_type, data}`, and a list as an array. An image whose bytes are elsewhere
//! has the fields of its [`Source`](harness_core::Source) in place of the last two, though the
//! program is told that a tool's image has bytes, and `image()` refuses it: give programs tools
//! that return images inline. An integer beyond ±(2^53 − 1),
//! which a JavaScript number would round, such as a 64-bit id, is a `BigInt`, and the types of
//! integers of 64 bits or more say so. `===` tells it from the number it equals, and mixing the two
//! in arithmetic throws. In arguments, output and the program's own `JSON.stringify`, a `BigInt` is
//! a JSON integer; one that 64 bits do not hold throws there.
//!
//! The program adds output with `text(value)`, `image(image)`, `console.log(...)` and its return
//! value, and can end early with `exit()`. Strings are added as they are and other values as JSON,
//! except that a returned image (`{type: "image", media_type, data}`, as tools return one) is
//! added as an image. A return value holding an image anywhere else fails the program, telling it
//! to use `image()`, since the image would otherwise reach the model as base64 text. The code
//! tool's result says whether the program completed and how long it ran, then shows the items in
//! order, numbered when there are several, and the `console` lines in one block after them. A
//! returned object's getters and `toJSON` run once. Half of a surrogate pair, which cutting a
//! string can leave in it, becomes U+FFFD in everything the program passes, outputs or throws. A
//! program that throws or runs out of time keeps its output: the call fails with that output,
//! images included, ending with the error's type, message and stack, cut to
//! [`VmLimits::max_diagnostic_bytes`].
//!
//! A program that calls `text("2 orders")` and `console.log("checked", 2)`, then returns
//! `{total: 42}`, gives this result, as one text block:
//!
//! ```text
//! Script completed
//! Wall time 0.0 seconds
//! Output:
//! ==> text 1/2 <==
//! 2 orders
//! ==> text 2/2 <==
//! {"total":42}
//! <console_output>
//! checked 2
//! </console_output>
//! ```
//!
//! An image is a block of its own, between the text before and after it.
//!
//! When the program returns, calls still running are cancelled and calls still waiting never
//! start, and the result says how many of each; sub-agents the cancelled calls spawned are
//! cancelled and waited for before the result is appended. Calls that finished keep their effects
//! even if the program then fails.
//!
//! # Bounds and isolation
//!
//! Each call runs in a fresh WebAssembly instance, so runs share nothing. [`VmLimits`] bounds its
//! time, memory, fuel, stack, tool calls and output; the model can only ask for a shorter
//! timeout. The description tells the model the timeout and how many calls a run makes and runs
//! at once, and each refusal names the limit it hit.
//!
//! A call beyond [`max_in_flight`](VmLimits::max_in_flight), or one whose arguments would take the
//! calls in flight past [`max_in_flight_bytes`](VmLimits::max_in_flight_bytes), waits and starts,
//! in the order the calls were made, as earlier ones finish; a call beyond
//! [`max_calls`](VmLimits::max_calls), or whose arguments alone exceed `max_in_flight_bytes`, is
//! refused. So `Promise.all` over more calls than `max_in_flight` runs them all, but over more
//! than `max_calls` fails at the first call past it, when the calls before it may already have
//! started. Waiting calls keep their arguments in the guest's memory, so `max_in_flight_bytes`
//! still bounds the arguments the host holds; many large waiting arguments can exhaust the guest's
//! memory and fail the run.
//!
//! The instance is the only isolation. The program has no filesystem, network, clock-driven
//! timers or process access, but the tools it calls act with their own authority: this is not an
//! OS sandbox.
//!
//! # Debug builds
//!
//! [`Vm::new`] compiles the guest with Cranelift. Debug builds and tests compile Cranelift
//! unoptimized by default, and then `Vm::new` takes about 15 s; with Cranelift optimized, about
//! 1.6 s. Cargo reads profile settings only from the workspace root, so a crate that builds a `Vm`
//! in debug builds should copy these overrides into its own root `Cargo.toml`:
//!
//! ```toml
//! [profile.dev.package.cranelift-codegen]
//! opt-level = 3
//!
//! [profile.dev.package.regalloc2]
//! opt-level = 3
//!
//! [profile.dev.package.wasmtime-internal-cranelift]
//! opt-level = 3
//! ```
//!
//! # The guest
//!
//! The QuickJS runtime is a Rust crate in the repository's `crates/harness-codemode/guest`,
//! compiled to WebAssembly and shipped as `guest.wasm`, which [`Vm::new`] embeds. Building this
//! crate needs no WebAssembly toolchain. [`Vm::from_guest`] loads another build, after checking
//! its imports, exports and memory. `guest.wasm` contains QuickJS-NG, rquickjs, wasi-libc and
//! other third-party code, whose notices are in `THIRD_PARTY_NOTICES`.

mod bounded;
mod declarations;
mod error;
mod limits;
mod output;
mod vm;

use std::sync::Arc;
use std::time::Duration;

use declarations::description;
pub use error::BuildError;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Image;
use harness_core::Part;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolErrorKind;
use harness_core::ToolOutput;
use harness_core::ToolSet;
use harness_core::ToolValue;
use harness_core::depth::MAX_DEPTH;
use harness_core::depth::dismantle;
use harness_core::depth::fits;
use harness_core::input_schema_for;
pub use limits::VmLimits;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
pub use vm::Vm;

/// The longest tool name a code tool accepts, for itself or the tools it holds.
pub(crate) const MAX_NAME_BYTES: usize = 128;

/// The largest integer up to which a JavaScript number holds every integer: 2^53 - 1.
pub(crate) const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A tool, named `code` unless renamed, that runs a JavaScript program over the tools it was built
/// with. Register it on an agent like any tool; the tools it holds need not be registered too.
/// Build one with [`CodeTool::builder`].
///
/// Each tool call the program makes runs through the agent's tool chain with
/// [`Cx::invoke_tool`], so tool middleware applies to it, and it is not added to the history.
/// Subscribers see each call's `ToolCallStarted` and `ToolCallCompleted`, whose origin names the
/// code tool's call as its parent. The program receives each call's result as its tool's output
/// schema describes it. A code tool runs only when the model calls it, never from another program.
/// Its programs call the tools it holds, whatever the request that offered it lists: a request
/// offering `code` but not a tool `code` holds still lets a program call that tool.
///
/// The tool's result says whether the program completed and how long it ran, then holds what
/// the program passed to `text` and `image`, its return value, and its `console` lines. A program
/// that fails keeps that output, ending with the error, in a failed call. Calls still running
/// when the program ends are cancelled; calls that finished keep their effects even if the
/// program then fails.
pub struct CodeTool {
    vm: Arc<Vm>,
    name: String,
    tools: Arc<ToolSet>,
    description: String,
    names: Vec<String>,
}

impl CodeTool {
    /// A builder for a code tool that runs programs in `vm`.
    pub fn builder(vm: Arc<Vm>) -> CodeToolBuilder {
        CodeToolBuilder { vm, name: "code".into(), tools: Vec::new() }
    }
}

/// Builds a [`CodeTool`]: its name and the tools its programs call.
pub struct CodeToolBuilder {
    vm: Arc<Vm>,
    name: String,
    tools: Vec<Arc<dyn DynTool>>,
}

impl CodeToolBuilder {
    /// Call the tool `name` instead of `code`, as when an agent has several code tools.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Let programs call `tool`. A code tool given here is declared like any other, but every
    /// call a program makes to it is refused.
    pub fn tool(mut self, tool: Arc<dyn DynTool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// The code tool. Fails if a name is empty or longer than 128 bytes, a schema nests more than
    /// 127 levels deep, or the tools do not form a [`ToolSet`].
    pub fn build(self) -> Result<CodeTool, BuildError> {
        check_name(&self.name)?;
        let mut names = Vec::new();
        for tool in &self.tools {
            let spec = tool.spec();
            check_name(&spec.name)?;
            let schemas = [("input", spec.input_schema), ("output", tool.output_schema())];
            for (which, schema) in schemas {
                if !fits(&schema, MAX_DEPTH) {
                    dismantle(schema);
                    return Err(BuildError::DeepSchema(spec.name, which));
                }
            }
            names.push(spec.name);
        }
        let description = description(&self.tools, self.vm.limits());
        let tools = ToolSet::new(self.tools).map_err(BuildError::Tools)?;
        Ok(CodeTool { vm: self.vm, name: self.name, tools: Arc::new(tools), description, names })
    }
}

fn check_name(name: &str) -> Result<(), BuildError> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(BuildError::ToolName(name.into()));
    }
    Ok(())
}

/// A program for a [`CodeTool`] to run.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeInput {
    /// The JavaScript to run, as the body of an async function.
    pub source: String,
    /// A deadline for the whole script, including the tool calls it waits on, in milliseconds.
    /// Defaults to the maximum.
    pub timeout_ms: Option<u64>,
}

/// What a [`CodeTool`] run showed: the header, the program's text and images in order, its
/// `console` lines and the host's notices, as text and images.
pub struct CodeOutput(Vec<Part>);

impl ToolOutput for CodeOutput {
    fn schema() -> Value {
        serde_json::json!({"type": "array", "items": {"anyOf": [{"type": "string"}, <Image as ToolOutput>::schema()]}})
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        Ok(ToolValue::Parts(self.0))
    }
}

impl Tool for CodeTool {
    type Input = CodeInput;
    type Output = CodeOutput;

    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn input_schema(&self) -> Value {
        let limits = self.vm.limits();
        let mut schema = input_schema_for::<CodeInput>();
        let properties = &mut schema["properties"];
        // `maxLength` counts characters and the limit bytes, so it can only be an upper bound.
        properties["source"]["maxLength"] = limits.max_source_bytes.into();
        properties["source"]["description"] = format!(
            "The JavaScript to run, as the body of an async function: at most {} bytes of UTF-8.",
            limits.max_source_bytes
        )
        .into();
        properties["timeout_ms"]["minimum"] = 1.into();
        properties["timeout_ms"]["maximum"] = (limits.max_timeout.as_millis() as u64).into();
        schema
    }
    async fn call(&self, input: CodeInput, cx: Cx) -> Result<CodeOutput, ToolError> {
        if cx.tool_depth() > 0 {
            return Err(ToolError::message(format!(
                "`{}` is a code tool, which runs only when the model calls it",
                self.name
            )));
        }
        let max = self.vm.limits().max_timeout;
        let timeout = match input.timeout_ms {
            None => max,
            Some(ms) => Some(ms)
                .filter(|&ms| ms > 0 && u128::from(ms) <= max.as_millis())
                .map(Duration::from_millis)
                .ok_or_else(|| {
                    ToolError::message(format!(
                        "invalid arguments: `timeout_ms` is not an integer from 1 to {}",
                        max.as_millis()
                    ))
                    .of_kind(ToolErrorKind::InvalidInput)
                })?,
        };
        self.vm.run(&input.source, &self.names, &self.tools, cx, timeout).await.map(CodeOutput)
    }
}
