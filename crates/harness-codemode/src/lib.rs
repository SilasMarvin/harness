//! [`CodeTool`]: a tool that runs a JavaScript program the model writes, in which the tools it was
//! built with are async functions. One program can call many tools, concurrently, and combine
//! their results before any of it reaches the model.
//!
//! Programs run in QuickJS compiled to WebAssembly, in a fresh instance per call with bounded
//! time, memory, fuel, calls and output (see [`Limits`]). The instance is the only isolation: a
//! program has no filesystem, network, clock-driven timers or state between runs, but the tools
//! it calls act with their own authority. Build one [`Vm`] during setup and share it.

mod bounded;
mod declarations;
mod error;
mod limits;
mod output;
mod vm;

use std::any::TypeId;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use declarations::description;
pub use error::Error;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::Image;
use harness_core::Part;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::ToolOutput;
use harness_core::ToolSet;
use harness_core::ToolValue;
use harness_core::schema_for;
pub use limits::Limits;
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
/// [`Cx::invoke_tool`], so tool middleware applies to it, and it is not added to the history. The
/// program receives each call's result as its tool's output schema describes it. A code tool
/// runs only when the model calls it, never from another program.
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
        CodeToolBuilder { vm, name: "code".into(), tools: Vec::new(), code_tools: Vec::new() }
    }
}

/// Builds a [`CodeTool`]: its name and the tools its programs call.
pub struct CodeToolBuilder {
    vm: Arc<Vm>,
    name: String,
    tools: Vec<Arc<dyn DynTool>>,
    /// The code tools among `tools`, which `build` refuses.
    code_tools: Vec<String>,
}

impl CodeToolBuilder {
    /// Call the tool `name` instead of `code`, as when an agent has several code tools.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Let programs call `tool`. [`build`](Self::build) fails for a code tool, which runs only
    /// when the model calls it.
    pub fn tool<T: Tool>(mut self, tool: Arc<T>) -> Self {
        if TypeId::of::<T>() == TypeId::of::<CodeTool>() {
            self.code_tools.push(Tool::name(&*tool).to_string());
        }
        self.tools.push(tool);
        self
    }

    /// Let programs call `tool`, whose schemas are known only at run time.
    pub fn dyn_tool(mut self, tool: Arc<dyn DynTool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// The code tool. Fails if a name is empty or longer than 128 bytes, two tools share a name,
    /// or a tool is a code tool.
    pub fn build(self) -> Result<CodeTool, Error> {
        check_name(&self.name)?;
        if let Some(name) = self.code_tools.into_iter().next() {
            return Err(Error::CodeTool(name));
        }
        let names = self.tools.iter().map(|tool| tool.name().to_string()).collect::<Vec<_>>();
        let mut seen = HashSet::new();
        for name in &names {
            check_name(name)?;
            if !seen.insert(name) {
                return Err(Error::DuplicateTool(name.clone()));
            }
        }
        let description = description(&self.tools, self.vm.limits());
        let tools = Arc::new(ToolSet::new(self.tools));
        Ok(CodeTool { vm: self.vm, name: self.name, tools, description, names })
    }
}

fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(Error::ToolName(name.into()));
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
pub struct ScriptOutput(Vec<Part>);

impl ToolOutput for ScriptOutput {
    fn schema() -> Value {
        serde_json::json!({"type": "array", "items": {"anyOf": [{"type": "string"}, <Image as ToolOutput>::schema()]}})
    }
    fn into_value(self) -> Result<ToolValue, ToolError> {
        Ok(ToolValue::Parts(self.0))
    }
}

#[async_trait]
impl Tool for CodeTool {
    type Input = CodeInput;
    type Output = ScriptOutput;

    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema(&self) -> Value {
        let limits = self.vm.limits();
        let mut schema = schema_for::<CodeInput>();
        let properties = &mut schema["properties"];
        // `maxLength` counts characters and the limit bytes, so it can only be an upper bound.
        properties["source"]["maxLength"] = limits.source_bytes.into();
        properties["source"]["description"] = format!(
            "The JavaScript to run, as the body of an async function: at most {} bytes of UTF-8.",
            limits.source_bytes
        )
        .into();
        properties["timeout_ms"]["minimum"] = 1.into();
        properties["timeout_ms"]["maximum"] = (limits.timeout.as_millis() as u64).into();
        schema
    }
    async fn call(&self, input: CodeInput, cx: Cx) -> Result<ScriptOutput, ToolError> {
        if cx.tool_depth() > 0 {
            return Err(ToolError::message(format!(
                "`{}` is a code tool, which runs only when the model calls it",
                self.name
            )));
        }
        let max = self.vm.limits().timeout;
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
        self.vm.run(&input.source, &self.names, &self.tools, cx, timeout).await.map(ScriptOutput)
    }
}
