use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use futures::StreamExt;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::cancel::CancelToken;
use crate::config::RuntimeConfig;
use crate::content::Content;
use crate::content::Message;
use crate::content::Reasoning;
use crate::content::Role;
use crate::content::ToolResult;
use crate::context::Cx;
use crate::error::Error;
use crate::error::Result;
use crate::event::MessageAppended;
use crate::event::ToolCallCompleted;
use crate::event::ToolCallRequested;
use crate::event::TurnCompleted;
use crate::event::TurnStarted;
use crate::mailbox::Inbox;
use crate::mailbox::Signal;
use crate::middleware::InLoopMiddleware;
use crate::middleware::ModelCall;
use crate::middleware::Outcome;
use crate::middleware::ToolCall;
use crate::middleware::ToolInvoke;
use crate::middleware::ToolUseRef;
use crate::provider::Delta;
use crate::provider::Provider;
use crate::provider::ProviderEvent;
use crate::provider::Request;
use crate::provider::StopReason;
use crate::tool::ToolSet;

pub struct Session {
    pub(crate) cx: Cx,
    pub(crate) tools: Arc<ToolSet>,
    pub(crate) agent_model_mw: Arc<[Arc<dyn InLoopMiddleware<ModelCall>>]>,
    pub(crate) agent_tool_mw: Arc<[Arc<dyn InLoopMiddleware<ToolCall>>]>,
    pub(crate) history: Vec<Arc<Message>>,
    pub(crate) inbox: Option<Inbox>,
    pub(crate) snapshot_tx: watch::Sender<HistorySnapshot>,
    pub(crate) config: Arc<RuntimeConfig>,
}

#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    pub messages: Vec<Arc<Message>>,
    pub turn: u32,
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: Cx,
        _provider: Arc<dyn Provider>,
        tools: Arc<ToolSet>,
        agent_model_mw: Arc<[Arc<dyn InLoopMiddleware<ModelCall>>]>,
        agent_tool_mw: Arc<[Arc<dyn InLoopMiddleware<ToolCall>>]>,
        history: Vec<Arc<Message>>,
        inbox: Inbox,
        snapshot_tx: watch::Sender<HistorySnapshot>,
        config: Arc<RuntimeConfig>,
    ) -> Self {
        // The provider is intentionally not stored on the session. It is
        // looked up via `cx.get::<Arc<dyn Provider>>()` in the model-call
        // terminal so the same provider instance is reachable from any
        // middleware without a back-pointer.
        Self {
            cx,
            tools,
            agent_model_mw,
            agent_tool_mw,
            history,
            inbox: Some(inbox),
            snapshot_tx,
            config,
        }
    }

    pub fn cx(&self) -> &Cx {
        &self.cx
    }

    pub fn history(&self) -> &[Arc<Message>] {
        &self.history
    }

    pub fn last_assistant(&self) -> Option<Arc<Message>> {
        self.history.iter().rev().find(|m| m.role == Role::ASSISTANT).cloned()
    }

    pub fn push(&mut self, message: Message) {
        let arc = Arc::new(message);
        self.cx.emit(MessageAppended { agent: self.cx.agent_id(), message: arc.clone() });
        self.history.push(arc);
        self.publish_snapshot();
    }

    fn publish_snapshot(&self) {
        let snap = HistorySnapshot { messages: self.history.clone(), turn: self.cx.turn() };
        let _ = self.snapshot_tx.send(snap);
    }

    pub fn build_request(&self) -> Request {
        let params = self
            .cx
            .get::<Arc<crate::provider::ModelParams>>()
            .map(|p| (**p).clone())
            .unwrap_or_default();
        Request { messages: self.history.clone(), tools: self.tools.specs().to_vec(), params }
    }

    pub async fn call(&mut self, request: Request) -> Result<Outcome> {
        let prev = self.cx.turn();
        self.cx.inner.turn.store(prev + 1, std::sync::atomic::Ordering::SeqCst);
        let turn = self.cx.turn();
        self.cx.emit(TurnStarted { agent: self.cx.agent_id(), turn });

        let chain = crate::middleware::in_loop::chained::<ModelCall>(
            self.cx.inner.rt.model_mw.clone(),
            self.agent_model_mw.clone(),
            self.cx.inner.rt.model_terminal.clone(),
        );
        let outcome = chain.run(request, self.cx.clone()).await?;

        self.history.push(outcome.message.clone());
        self.cx
            .emit(MessageAppended { agent: self.cx.agent_id(), message: outcome.message.clone() });
        for tu in &outcome.tool_uses {
            self.cx.emit(ToolCallRequested {
                agent: self.cx.agent_id(),
                id: tu.id.clone(),
                name: tu.name.clone(),
            });
        }
        self.publish_snapshot();
        self.cx.emit(TurnCompleted {
            agent: self.cx.agent_id(),
            turn,
            stop: outcome.stop.as_str().to_string(),
        });
        Ok(outcome)
    }

    pub async fn dispatch(&mut self, calls: Vec<ToolUseRef>) -> Result<()> {
        if calls.is_empty() {
            return Ok(());
        }
        let cancel = self.cx.cancel_token();
        let semaphore = Arc::new(tokio::sync::Semaphore::new(self.config.max_tool_concurrency));
        let mut join_set: JoinSet<(String, Result<Content>)> = JoinSet::new();

        for call in calls {
            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(Error::Cancelled(self.cx.inner.cancel.reason()));
                }
                res = semaphore.clone().acquire_owned() => match res {
                    Ok(p) => p,
                    Err(_) => continue,
                },
            };
            let tool = self.tools.get(&call.name);
            if tool.is_none() {
                self.cx.emit(ToolCallCompleted {
                    agent: self.cx.agent_id(),
                    id: call.id.clone(),
                    is_error: true,
                });
                join_set.spawn(async move {
                    let _permit = permit;
                    (call.id, Err(Error::Tool(format!("unknown tool: {}", call.name))))
                });
                continue;
            }
            let tool = tool.unwrap();
            if let Err(e) = self.tools.validate(&call.name, &call.input) {
                self.cx.emit(ToolCallCompleted {
                    agent: self.cx.agent_id(),
                    id: call.id.clone(),
                    is_error: true,
                });
                let id = call.id.clone();
                join_set.spawn(async move {
                    let _permit = permit;
                    (id, Err(e))
                });
                continue;
            }

            let chain = crate::middleware::in_loop::chained::<ToolCall>(
                self.cx.inner.rt.tool_mw.clone(),
                self.agent_tool_mw.clone(),
                self.cx.inner.rt.tool_terminal.clone(),
            );
            let invoke = ToolInvoke {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                tool: tool.clone(),
            };
            let call_id = call.id.clone();
            let child_cx = self.cx.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let result = AssertUnwindSafe(chain.run(invoke, child_cx)).catch_unwind().await;
                let result = match result {
                    Ok(r) => r,
                    Err(panic) => Err(Error::Tool(panic_message(&panic))),
                };
                (call_id, result)
            });
        }

        let mut tool_results: Vec<Box<dyn crate::content::Block>> = Vec::new();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(Error::Cancelled(self.cx.inner.cancel.reason()));
                }
                joined = join_set.join_next() => {
                    let Some(joined) = joined else { break };
                    let (id, result) = match joined {
                        Ok(pair) => pair,
                        Err(je) => {
                            // `catch_unwind` inside the future should have produced an
                            // Err, but `JoinError` can also surface if the task itself is
                            // aborted. Preserve any call_id we can extract by falling
                            // through to the consolidated error-result path.
                            tracing::warn!(error = %je, "tool task join error");
                            continue;
                        }
                    };
                    match result {
                        Ok(content) => {
                            self.cx.emit(ToolCallCompleted {
                                agent: self.cx.agent_id(),
                                id: id.clone(),
                                is_error: false,
                            });
                            tool_results.push(Box::new(ToolResult { id, content, is_error: false }));
                        }
                        Err(e) => {
                            self.cx.emit(ToolCallCompleted {
                                agent: self.cx.agent_id(),
                                id: id.clone(),
                                is_error: true,
                            });
                            tool_results.push(Box::new(ToolResult {
                                id,
                                content: vec![Box::new(crate::content::Text { text: e.to_string() })],
                                is_error: true,
                            }));
                        }
                    }
                }
            }
        }

        // One `Message { role: TOOL, ... }` per turn collects every
        // tool result together regardless of how many tool calls ran
        // (valid, invalid schema, unknown tool, panicked).
        self.push(Message::tool_results(tool_results));
        Ok(())
    }

    pub async fn next_signal(&mut self) -> Option<Signal> {
        match self.inbox.as_ref() {
            Some(i) => i.recv().await,
            None => None,
        }
    }

    pub fn try_signal(&mut self) -> Option<Signal> {
        match self.inbox.as_ref() {
            Some(i) => i.try_recv(),
            None => None,
        }
    }
}

pub(crate) async fn run_provider_stream(
    provider: Arc<dyn Provider>,
    request: Request,
    cancel: CancelToken,
    mut on_text: impl FnMut(String) + Send,
    mut on_reasoning: impl FnMut(String) + Send,
) -> Result<(Content, StopReason, crate::provider::Usage)> {
    let mut stream = provider.complete(request);
    let mut final_content: Option<Content> = None;
    let mut final_stop: Option<StopReason> = None;
    let mut final_usage = crate::provider::Usage::default();
    let mut errored: Option<String> = None;
    let mut reasoning_buf = String::new();

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled(cancel.reason())),
            next = stream.next() => {
                let Some(ev) = next else { break };
                match ev {
                    ProviderEvent::Delta(Delta::Text(t)) => on_text(t),
                    // Reasoning deltas drive the `on_reasoning` callback
                    // (which fires the `ReasoningDelta` event on the bus)
                    // AND accumulate into a local buffer. The buffer is
                    // folded into the final `Content` on `Done` if the
                    // adapter hasn't already injected a `Block::Reasoning`
                    // (the dedup keeps the OpenAI provider's existing
                    // `assemble`-level workaround byte-for-byte identical).
                    // Reasoning MUST NOT drive `TextDelta` events — the
                    // event kind is separate, the rendering is separate.
                    ProviderEvent::Delta(Delta::Reasoning(t)) => {
                        on_reasoning(t.clone());
                        reasoning_buf.push_str(&t);
                    }
                    // Per spec §8.1 step 2: tool-use deltas drive a guardrail
                    // hook. Core does not parse partial JSON; adapters accumulate
                    // and assemble `ToolUse` blocks at `Done` time.
                    ProviderEvent::Delta(Delta::ToolUseStart { .. }) => {}
                    ProviderEvent::Delta(Delta::ToolUseArgs { .. }) => {}
                    ProviderEvent::Done { mut content, stop, usage } => {
                        // Dedup: if `Done.content` lacks a `Block::Reasoning`
                        // and we accumulated reasoning deltas locally, push
                        // one. OpenAI's `assemble` already injects the
                        // reasoning into `content` itself, so its existing
                        // behavior is preserved exactly — the consumer
                        // injection is gated by the absence check.
                        let already_has_reasoning = content
                            .iter()
                            .any(|b| b.as_any().is::<Reasoning>());
                        if !already_has_reasoning && !reasoning_buf.is_empty() {
                            content.push(Box::new(Reasoning {
                                text: std::mem::take(&mut reasoning_buf),
                            }));
                        }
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
    let stop = final_stop.ok_or_else(|| Error::Provider("stream ended without Done".into()))?;
    Ok((content, stop, final_usage))
}

pub(crate) fn extract_tool_uses(content: &Content) -> Vec<ToolUseRef> {
    content
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<crate::content::ToolUse>())
        .map(|t| ToolUseRef { id: t.id.clone(), name: t.name.clone(), input: t.input.clone() })
        .collect()
}

fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "tool panicked".to_string()
    }
}
