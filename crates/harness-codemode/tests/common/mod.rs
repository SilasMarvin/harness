//! Reading code-tool results in tests.

#![allow(dead_code)]

use harness_core::Block;
use harness_core::Json;
use harness_core::Text;
use harness_core::ToolError;
use harness_core::ToolValue;
use serde_json::Value;
use serde_json::json;

/// A result as the model sees it: content blocks from the history, or a tool's value.
pub trait Shown {
    fn content(&self) -> Vec<Box<dyn Block>>;
}

impl Shown for [Box<dyn Block>] {
    fn content(&self) -> Vec<Box<dyn Block>> {
        harness_core::clone_content(self)
    }
}

impl Shown for Vec<Box<dyn Block>> {
    fn content(&self) -> Vec<Box<dyn Block>> {
        harness_core::clone_content(self)
    }
}

impl Shown for ToolValue {
    fn content(&self) -> Vec<Box<dyn Block>> {
        self.clone().into_content()
    }
}

/// The text a provider shows the model for a result: text as written, JSON as its text.
pub fn shown(result: &(impl Shown + ?Sized)) -> String {
    result
        .content()
        .iter()
        .filter_map(|block| {
            let any = block.as_any();
            any.downcast_ref::<Text>()
                .map(|t| t.text.clone())
                .or_else(|| any.downcast_ref::<Json>().map(|j| j.value.to_string()))
        })
        .collect()
}

/// What a code tool's result shows after its header: the script's output and, if it failed, the
/// error after `Script error:`, which is all a result without output shows.
pub fn body(result: &(impl Shown + ?Sized)) -> String {
    let text = shown(result);
    let output = text.split_once("\nOutput:").map_or(text.as_str(), |(_, output)| output);
    let output = output.strip_prefix('\n').unwrap_or(output);
    output.strip_prefix("Script error:\n").unwrap_or(output).to_string()
}

/// What a code tool's script returned when it output nothing else: its result's body as JSON, or
/// as a string when it is not JSON. Any other tool's text is read the same way.
pub fn returned(result: &(impl Shown + ?Sized)) -> Value {
    let body = body(result);
    serde_json::from_str(&body).unwrap_or(Value::String(body))
}

/// One JSON block of `value`, as a tool returns it.
pub fn json(value: impl serde::Serialize) -> harness_core::Result<ToolValue, ToolError> {
    Ok(harness_core::ToolValue::Json(serde_json::to_value(value).expect("serializable")))
}

/// The model tool use a nested call serves, or null for a call that answers the model itself.
pub fn parent(invoke: &harness_core::ToolInvoke) -> Value {
    if invoke.depth() == 0 { Value::Null } else { json!(invoke.cx.tool_use_id()) }
}

/// A code tool in `vm` over `tools`, whose schemas are known only at run time.
pub fn code_tool(
    vm: std::sync::Arc<harness_codemode::Vm>,
    tools: Vec<std::sync::Arc<dyn harness_core::DynTool>>,
) -> harness_codemode::CodeToolBuilder {
    tools
        .into_iter()
        .fold(harness_codemode::CodeTool::builder(vm), |code, tool| code.dyn_tool(tool))
}
