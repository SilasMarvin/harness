use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::agent::AgentHandle;
use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::cx::CallState;
use crate::depth::MAX_DEPTH;
use crate::depth::dismantle;
use crate::depth::fits;
use crate::driver::checked_value;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::event::ModelAttemptFailed;
use crate::event::ModelAttemptStarted;
use crate::event::TextDelta;
use crate::event::ThinkingDelta;
use crate::event::ToolInputDelta;
use crate::harness::panic_message;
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
use crate::provider::Delta;
use crate::provider::ModelRequest;
use crate::provider::Provider;
use crate::provider::ProviderError;
use crate::provider::ProviderEvent;
use crate::provider::StopReason;
use crate::session::Outcome;
use crate::subscription::Event;
use crate::tool::ToolSet;
use crate::tool::ToolValue;

pub(crate) struct SpawnTerminal;

#[async_trait]
impl Terminal<Spawn> for SpawnTerminal {
    async fn run(&self, req: SpawnReq) -> Result<AgentHandle> {
        crate::spawn::start(req).await
    }
}

pub(crate) struct ModelCallTerminal;

#[async_trait]
impl Terminal<ModelCall> for ModelCallTerminal {
    async fn run(&self, req: ModelCallReq) -> Result<Outcome> {
        let ModelCallReq { request, provider, turn: _, cx } = req;
        let agent = cx.agent_id();
        let (call, attempt) = cx.next_attempt();
        let model = provider.model().to_string();
        cx.telemetry(ModelAttemptStarted { agent, call, attempt, model });
        let rt = cx.runtime().clone();
        let state = cx.call_state().cloned();
        let stop = cx.cancel_token();
        let failed = FailedAttempt { state: state.clone(), attempt, stop: Some(stop.clone()) };
        let on_delta = move |delta: Delta| {
            let event = match delta {
                Delta::Text(text) => {
                    if let Some(state) = &state {
                        state.streamed(attempt, &text);
                    }
                    Event::from(TextDelta { agent, call, text })
                }
                Delta::Thinking(text) => Event::from(ThinkingDelta { agent, call, text }),
                Delta::ToolInput { tool_use, name, json } => {
                    Event::from(ToolInputDelta { agent, call, tool_use, name, json })
                }
            };
            rt.events.emit(Arc::new(event));
        };

        let streamed = run_provider_stream(provider, request, stop, on_delta).await;
        let (content, stop, usage) = match streamed {
            Err(e) if !matches!(e, Error::Cancelled) => {
                let error = e.to_string();
                if let Some(state) = cx.call_state() {
                    state.forget(attempt);
                }
                cx.telemetry(ModelAttemptFailed { agent, call, attempt, error });
                return Err(e);
            }
            other => other?,
        };
        failed.replied();
        let message = Arc::new(Message { role: Role::Assistant, content });
        Ok(Outcome::new(message, stop, usage))
    }
}

/// Forgets what an attempt streamed when it is dropped, because the attempt failed or a middleware
/// gave it up, unless the call was stopped: then it is what an interrupt keeps.
struct FailedAttempt {
    state: Option<Arc<CallState>>,
    attempt: u32,
    /// Stops the call. `None` once the attempt has its reply.
    stop: Option<CancellationToken>,
}

impl FailedAttempt {
    fn replied(mut self) {
        self.stop = None;
    }
}

impl Drop for FailedAttempt {
    fn drop(&mut self) {
        if let (Some(state), Some(stop)) = (&self.state, &self.stop)
            && !stop.is_cancelled()
        {
            state.forget(self.attempt);
        }
    }
}

async fn run_provider_stream(
    provider: Arc<dyn Provider>,
    request: ModelRequest,
    cancel: CancellationToken,
    mut on_delta: impl FnMut(Delta) + Send,
) -> Result<(Content, StopReason, crate::provider::Usage)> {
    let mut stream = provider.complete(request);
    let mut final_content: Option<Content> = None;
    let mut final_stop: Option<StopReason> = None;
    let mut final_usage = crate::provider::Usage::default();
    let mut errored: Option<ProviderError> = None;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            next = stream.next() => {
                let Some(ev) = next else { break };
                match ev {
                    ProviderEvent::Delta(delta) => on_delta(delta),
                    ProviderEvent::Done { content, stop, usage } => {
                        final_content = Some(content);
                        final_stop = Some(stop);
                        final_usage = usage;
                    }
                    ProviderEvent::Error(e) => errored = Some(e),
                }
            }
        }
    }

    if let Some(err) = errored {
        return Err(Error::Provider(err));
    }
    let content = final_content.unwrap_or_default();
    let stop = final_stop.ok_or_else(|| ProviderError::stream("stream ended without Done"))?;
    Ok((content, stop, final_usage))
}

/// Run a tool call through `chain`, turning a panic into a failed call.
pub(crate) async fn run_tool_chain(
    chain: Next<ToolCall>,
    req: ToolCallReq,
) -> Result<ToolValue, ToolError> {
    match AssertUnwindSafe(chain.run(req)).catch_unwind().await {
        Ok(result) => result,
        Err(panic) => Err(ToolError::message(format!("tool panicked: {}", panic_message(&panic)))),
    }
}

pub(crate) struct ToolCallTerminal;

#[async_trait]
impl Terminal<ToolCall> for ToolCallTerminal {
    async fn run(&self, req: ToolCallReq) -> Result<ToolValue, ToolError> {
        if !fits(&req.input, MAX_DEPTH) {
            dismantle(req.input);
            return Err(ToolError::message(format!(
                "invalid arguments: they nest more than {MAX_DEPTH} levels deep"
            )));
        }
        if !req.input.is_object() {
            return Err(ToolError::message(format!(
                "invalid arguments: expected a JSON object, got: {}",
                truncated_raw(&req.input)
            )));
        }
        let tool = req
            .tools
            .get(&req.name)
            .ok_or_else(|| ToolError::message(unknown_tool(&req.name, &req.tools)))?;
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
