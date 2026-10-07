//! A composable JavaScript tool backed by QuickJS in WebAssembly.
//!
//! Construct a [`Vm`] from a matching guest artifact, then give [`CodeTool::new`] the
//! native tool collection to expose through JavaScript. The code tool implements
//! [`Tool`] and can be registered alongside ordinary tools.

mod limits;
mod output;
mod vm;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use anyhow::ensure;
use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Error;
use harness_core::OwnedAgents;
use harness_core::Text;
use harness_core::Tool;
use harness_core::ToolSet;
use harness_core::ToolSpec;
pub use limits::Limits;
use output::ByteCounter;
use output::bounded_message;
use serde_json::Value;
use serde_json::json;
use vm::ExecutionLimits;
use vm::ExecutionStats;
pub use vm::Vm;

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
            match outcome {
                Err(error @ Error::Journal(_)) if !matches!(&result, Err(Error::Journal(_))) => {
                    result = Err(error);
                }
                Err(error @ Error::ShutDown)
                    if !matches!(&result, Err(Error::ShutDown | Error::Journal(_))) =>
                {
                    result = Err(error);
                }
                _ => {}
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
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use harness_core::Content;
    use harness_core::Cx;
    use harness_core::Tool;
    use harness_core::ToolSet;
    use serde_json::Value;
    use serde_json::json;

    use super::declarations;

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
}
