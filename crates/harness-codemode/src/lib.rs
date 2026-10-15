//! [`CodeTool`]: a tool that runs a JavaScript program the model writes, in which the tools it was
//! built with are async functions. One program can call many tools, concurrently, and combine
//! their results before any of it reaches the model.
//!
//! Programs run in QuickJS compiled to WebAssembly, in a fresh instance per call with bounded
//! time, memory, fuel, calls and output (see [`VmLimits`]). The instance is the only isolation: a
//! program has no filesystem, network, clock-driven timers or state between runs, but the tools
//! it calls act with their own authority. Build one [`Vm`] during setup and share it.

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
use harness_core::ToolOutput;
use harness_core::ToolSet;
use harness_core::ToolValue;
use harness_core::input_schema_for;
pub use limits::VmLimits;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
pub use vm::Vm;

/// The longest tool name a code tool accepts, for itself or the tools it holds.
pub(crate) const MAX_NAME_BYTES: usize = 128;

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

    /// The code tool. Fails if a name is empty or longer than 128 bytes, or the tools do not form
    /// a [`ToolSet`].
    pub fn build(self) -> Result<CodeTool, BuildError> {
        check_name(&self.name)?;
        let names = self.tools.iter().map(|tool| tool.spec().name).collect::<Vec<_>>();
        for name in &names {
            check_name(name)?;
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
                })?,
        };
        self.vm.run(&input.source, &self.names, &self.tools, cx, timeout).await.map(CodeOutput)
    }
}
