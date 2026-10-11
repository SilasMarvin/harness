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

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use declarations::declarations;
pub use error::Error;
use harness_core::Content;
use harness_core::Cx;
use harness_core::DynTool;
use harness_core::ToolSet;
pub use limits::Limits;
use serde_json::Value;
use serde_json::json;
pub use vm::Vm;

/// The longest tool name a code tool accepts, for itself or the tools it holds.
pub(crate) const MAX_NAME_BYTES: usize = 128;

/// A tool, named `code` unless renamed, that runs a JavaScript program over the tools it was built
/// with. Register it on an agent like any tool; the tools it holds need not be registered too.
///
/// Each tool call the program makes runs through the agent's tool chain with
/// [`Cx::invoke_tool`], so tool middleware applies to it, and it is not added to the history.
/// The program's result is what it returns, as text or JSON, plus anything it passed to `text`
/// or `image`. Calls still running when the program returns are cancelled; calls that finished
/// keep their effects even if the program then fails.
pub struct CodeTool {
    vm: Arc<Vm>,
    name: String,
    tools: Arc<ToolSet>,
    description: String,
    names: Vec<String>,
}

impl CodeTool {
    /// A code tool over `tools`. Fails if two tools share a name or a name is empty or longer
    /// than 128 bytes.
    pub fn new(vm: Arc<Vm>, tools: Vec<Arc<dyn DynTool>>) -> Result<Self, Error> {
        let names = tools.iter().map(|tool| tool.name().to_string()).collect::<Vec<_>>();
        let mut seen = HashSet::new();
        for name in &names {
            check_name(name)?;
            if !seen.insert(name) {
                return Err(Error::DuplicateTool(name.clone()));
            }
        }
        let description = format!(
            "Run a JavaScript program with top-level await. Each tool below is an async function \
             on `tools`; call several at once with Promise.all. Return a value to answer with \
             it, or add output with text(value) and image({{type: \"image\", media_type, \
             data}}). Calls still running when the program returns are cancelled. There is no \
             filesystem, network, timers or state between runs. Tool calls that finished keep \
             their effects even if the program fails.\n\n{}",
            declarations(&tools)
        );
        let tools = Arc::new(ToolSet::new(tools));
        Ok(Self { vm, name: "code".into(), tools, description, names })
    }

    /// Call the tool `name` instead of `code`, as when an agent has several code tools.
    pub fn with_name(mut self, name: impl Into<String>) -> Result<Self, Error> {
        let name = name.into();
        check_name(&name)?;
        self.name = name;
        Ok(self)
    }
}

fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        return Err(Error::ToolName(name.into()));
    }
    Ok(())
}

#[async_trait]
impl DynTool for CodeTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn schema(&self) -> Value {
        let limits = self.vm.limits();
        json!({"type":"object","additionalProperties":false,"required":["source"],"properties":{
            "source":{"type":"string","maxLength":limits.source_bytes},
            "timeout_ms":{"type":"integer","minimum":1,"maximum":limits.timeout.as_millis() as u64}
        }})
    }
    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        let invalid = |what: &str| harness_core::Error::Tool(format!("invalid input: {what}"));
        let source = input["source"].as_str().ok_or_else(|| invalid("`source` is not a string"))?;
        let max = self.vm.limits().timeout;
        let timeout = match input.get("timeout_ms") {
            None => max,
            Some(ms) => ms
                .as_u64()
                .filter(|&ms| ms > 0 && u128::from(ms) <= max.as_millis())
                .map(Duration::from_millis)
                .ok_or_else(|| {
                    invalid(&format!(
                        "`timeout_ms` is not an integer from 1 to {}",
                        max.as_millis()
                    ))
                })?,
        };
        self.vm.run(source, &self.names, &self.tools, cx, timeout).await
    }
}
