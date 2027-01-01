use std::mem::discriminant;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;

use crate::agent::AgentHandle;
use crate::attempt::Running;
use crate::content::Content;
use crate::content::Message;
use crate::depth::MAX_DEPTH;
use crate::depth::dismantle;
use crate::depth::fits;
use crate::driver::checked_value;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::error::ToolErrorKind;
use crate::foreign;
use crate::foreign::Guarded;
use crate::middleware::ContextUpdate;
use crate::middleware::ContextUpdateReq;
use crate::middleware::ModelCall;
use crate::middleware::ModelCallReq;
use crate::middleware::Next;
use crate::middleware::Spawn;
use crate::middleware::SpawnReq;
use crate::middleware::Terminal;
use crate::middleware::ToolCall;
use crate::middleware::ToolCallReq;
use crate::provider::ModelRequest;
use crate::provider::Provider;
use crate::provider::ProviderError;
use crate::provider::ProviderEvent;
use crate::provider::StopReason;
use crate::provider::Usage;
use crate::session::Outcome;
use crate::tool::ToolSet;
use crate::tool::ToolValue;
use crate::watched::Stop;

pub(crate) struct SpawnTerminal;

#[async_trait]
impl Terminal<Spawn> for SpawnTerminal {
    async fn run(&self, req: SpawnReq) -> Result<AgentHandle> {
        let failed = req.failed.clone();
        crate::spawn::start(req).await.inspect_err(|error| {
            let _ = failed.set(discriminant(error));
        })
    }
}

pub(crate) struct ModelCallTerminal;

#[async_trait]
impl Terminal<ModelCall> for ModelCallTerminal {
    async fn run(&self, req: ModelCallReq) -> Result<Outcome> {
        let ModelCallReq { request, provider, turn: _, cx } = req;
        // Fails for a middleware that kept `next` until its call had ended.
        let mut attempt = Running::start(&cx, provider.model().to_string())?;
        match run_provider_stream(provider, request, &mut attempt).await {
            Ok((content, stop, usage)) => Ok(attempt.replied(content, stop, usage)),
            Err(Error::Cancelled) => Err(Error::Cancelled),
            Err(error) => {
                attempt.failed(&error);
                Err(error)
            }
        }
    }
}

/// Read a call's reply. The first [`ProviderEvent::Done`] or [`ProviderEvent::Error`] ends it.
async fn run_provider_stream(
    provider: Arc<dyn Provider>,
    request: ModelRequest,
    attempt: &mut Running,
) -> Result<(Content, StopReason, Usage)> {
    let provider = Guarded::new(provider);
    let mut stream = Guarded::new(provider.complete(request));
    loop {
        let event = tokio::select! {
            biased;
            () = attempt.stop().signal().wait() => return Err(Error::Cancelled),
            event = stream.next() => event,
        };
        match event {
            Some(ProviderEvent::Delta(delta)) => attempt.streamed(delta),
            Some(ProviderEvent::Usage(usage)) => attempt.used(usage),
            Some(ProviderEvent::Done { content, stop, usage }) => {
                return Ok((content, stop, usage));
            }
            Some(ProviderEvent::Error(error)) => return Err(Error::Provider(error)),
            None => return Err(ProviderError::stream("stream ended without Done").into()),
        }
    }
}

/// Run a tool call through `chain` until `stop`, turning a panic into a failed call.
pub(crate) async fn run_tool_chain(
    stop: &Stop,
    chain: Next<ToolCall>,
    req: ToolCallReq,
) -> Result<ToolValue, ToolError> {
    match foreign::run_until(stop.signal(), || chain.run(req)).await {
        None => Err(Error::Cancelled.into()),
        Some(Ok(result)) => result,
        Some(Err(panic)) => Err(ToolError::message(format!("tool panicked: {panic}"))),
    }
}

pub(crate) struct ToolCallTerminal;

#[async_trait]
impl Terminal<ToolCall> for ToolCallTerminal {
    async fn run(&self, req: ToolCallReq) -> Result<ToolValue, ToolError> {
        // As when a middleware kept `next` until its call had ended.
        if req.cx.stop().signal().is_fired() {
            return Err(Error::Cancelled.into());
        }
        if !fits(&req.input, MAX_DEPTH) {
            dismantle(req.input);
            return Err(ToolError::message(format!(
                "invalid arguments: they nest more than {MAX_DEPTH} levels deep"
            ))
            .of_kind(ToolErrorKind::InvalidInput));
        }
        if !req.input.is_object() {
            return Err(ToolError::message(format!(
                "invalid arguments: expected a JSON object, got: {}",
                truncated_raw(&req.input)
            ))
            .of_kind(ToolErrorKind::InvalidInput));
        }
        let tool = req.tools.get(&req.name).ok_or_else(|| {
            ToolError::message(unknown_tool(&req.name, &req.tools))
                .of_kind(ToolErrorKind::UnknownTool)
        })?;
        if tool.must_finish() {
            req.cx.must_finish()?;
        }
        checked_value(tool.invoke(req.input, req.cx).await)
    }
}

/// The error for a call to `name`, which `tools` lacks, naming the tools it holds.
fn unknown_tool(name: &str, tools: &ToolSet) -> String {
    let names: Vec<&str> = tools.specs().iter().map(|spec| spec.name.as_str()).collect();
    if names.is_empty() {
        format!("unknown tool: {name}; no tools are available")
    } else {
        format!("unknown tool: {name}; the available tools are {}", names.join(", "))
    }
}

/// Raw text of a tool input for an error message, cut to a bounded length.
fn truncated_raw(input: &serde_json::Value) -> String {
    const MAX_CHARS: usize = 200;
    let raw = match input {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    match raw.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}...", &raw[..cut]),
        None => raw,
    }
}

pub(crate) struct ContextUpdateTerminal;
#[async_trait]
impl Terminal<ContextUpdate> for ContextUpdateTerminal {
    async fn run(&self, input: ContextUpdateReq) -> Result<Vec<Arc<Message>>> {
        Ok(input.history)
    }
}
