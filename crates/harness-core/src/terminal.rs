use std::mem::discriminant;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;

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
        let agent = cx.agent_id();
        let model = provider.model().to_string();
        let driver = cx.driver().clone();
        // Not for a middleware that kept `next` until its call had ended.
        let started = driver.start_in(cx.scope(), || {
            let (call, attempt) = cx.next_attempt();
            let started = ModelAttemptStarted { agent, call, attempt, model };
            ((call, attempt), started.into())
        });
        let (call, attempt) = started.map_err(|_| Error::Cancelled)?;
        let state = cx.call_state().cloned();
        let stop = cx.stop().clone();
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
            driver.publish(event);
        };

        let streamed = run_provider_stream(provider, request, &stop, on_delta).await;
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
    stop: Option<Arc<Stop>>,
}

impl FailedAttempt {
    fn replied(mut self) {
        self.stop = None;
    }
}

impl Drop for FailedAttempt {
    fn drop(&mut self) {
        if let (Some(state), Some(stop)) = (&self.state, &self.stop)
            && !stop.signal().is_fired()
        {
            state.forget(self.attempt);
        }
    }
}

/// Read a call's reply. The first [`ProviderEvent::Done`] or [`ProviderEvent::Error`] ends it.
async fn run_provider_stream(
    provider: Arc<dyn Provider>,
    request: ModelRequest,
    stop: &Stop,
    mut on_delta: impl FnMut(Delta) + Send,
) -> Result<(Content, StopReason, crate::provider::Usage)> {
    let provider = Guarded::new(provider);
    let mut stream = Guarded::new(provider.complete(request));
    loop {
        let event = tokio::select! {
            biased;
            () = stop.signal().wait() => return Err(Error::Cancelled),
            event = stream.next() => event,
        };
        match event {
            Some(ProviderEvent::Delta(delta)) => on_delta(delta),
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
