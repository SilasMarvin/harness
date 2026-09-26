use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use futures::StreamExt;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::task::JoinSet;

use crate::config::RuntimeConfig;
use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::content::Text;
use crate::content::ToolResult;
use crate::content::ToolUse;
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
use crate::middleware::ModelCall;
use crate::middleware::ModelCallReq;
use crate::middleware::Next;
use crate::middleware::Outcome;
use crate::middleware::ToolCall;
use crate::middleware::ToolInvoke;
use crate::provider::Delta;
use crate::provider::ModelParams;
use crate::provider::Provider;
use crate::provider::ProviderError;
use crate::provider::ProviderEvent;
use crate::provider::Request;
use crate::provider::StopReason;
use crate::tool::ToolSet;

/// An agent's running state, owned by its [`Policy`](crate::Policy): its history, model and tool
/// chains, and inbox.
///
/// The history is always valid provider input: [`call`](Self::call) refuses to run while tool
/// uses are unanswered, and [`push`](Self::push) refuses anything but a tool message then.
pub struct Session {
    pub(crate) cx: Cx,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) params: ModelParams,
    pub(crate) tools: Arc<ToolSet>,
    pub(crate) model_chain: Next<ModelCall>,
    pub(crate) tool_chain: Next<ToolCall>,
    pub(crate) history: Vec<Arc<Message>>,
    pub(crate) inbox: Inbox,
    pub(crate) snapshot_tx: watch::Sender<HistorySnapshot>,
    pub(crate) config: Arc<RuntimeConfig>,
}

/// A copy of an agent's history, published by its session after every append.
#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    /// The history.
    pub messages: Vec<Arc<Message>>,
    /// The agent's turn counter.
    pub turn: u32,
}

impl Session {
    /// This agent's context.
    pub fn cx(&self) -> &Cx {
        &self.cx
    }

    /// The agent's history.
    pub fn history(&self) -> &[Arc<Message>] {
        &self.history
    }

    /// The latest assistant message.
    pub fn last_assistant(&self) -> Option<Arc<Message>> {
        self.history.iter().rev().find(|m| m.role == Role::Assistant).cloned()
    }

    /// Append `message` to the history. With a journal installed, returns once the message is
    /// journaled; a failed write is an [`Error::Journal`] and leaves the history unchanged.
    ///
    /// Fails with [`Error::UnansweredToolUses`] if the history ends with unanswered tool uses and
    /// `message` is not a [`Role::Tool`] message.
    pub async fn push(&mut self, message: Message) -> Result<()> {
        if message.role != Role::Tool {
            self.check_answered()?;
        }
        self.append(Arc::new(message)).await?;
        self.publish_snapshot();
        Ok(())
    }

    async fn append(&mut self, message: Arc<Message>) -> Result<()> {
        let event =
            Arc::new(MessageAppended { agent: self.cx.agent_id(), message: message.clone() });
        self.cx.inner.writer.record(&self.cx.inner.rt, vec![event]).await?;
        self.history.push(message);
        Ok(())
    }

    fn publish_snapshot(&self) {
        let snap = HistorySnapshot { messages: self.history.clone(), turn: self.cx.turn() };
        let _ = self.snapshot_tx.send(snap);
    }

    /// A request for the whole history with the agent's tools and model params.
    pub fn build_request(&self) -> Request {
        Request {
            messages: self.history.clone(),
            tools: self.tools.specs().to_vec(),
            params: self.params.clone(),
        }
    }

    /// Tool uses of the latest assistant message that no later tool result answers.
    pub fn unanswered_tool_uses(&self) -> Vec<ToolUse> {
        let Some(last) = self.history.iter().rposition(|m| m.role == Role::Assistant) else {
            return Vec::new();
        };
        let mut pending: Vec<ToolUse> =
            self.history[last].tool_uses().into_iter().cloned().collect();
        for message in &self.history[last + 1..] {
            for block in &message.content {
                if let Some(result) = block.as_any().downcast_ref::<ToolResult>() {
                    pending.retain(|tu| tu.id != result.id);
                }
            }
        }
        pending
    }

    fn check_answered(&self) -> Result<()> {
        let pending = self.unanswered_tool_uses();
        if pending.is_empty() {
            Ok(())
        } else {
            Err(Error::UnansweredToolUses(pending.into_iter().map(|tu| tu.id).collect()))
        }
    }

    /// One model call, then [`dispatch`](Self::dispatch) of the reply's tool uses, whatever the
    /// stop reason.
    pub async fn step(&mut self, request: Request) -> Result<Outcome> {
        let outcome = self.call(request).await?;
        self.dispatch().await?;
        Ok(outcome)
    }

    /// One model call through the model chain. The reply is appended to the history, journaled
    /// first, before this returns. A call that fails or is cancelled appends nothing.
    ///
    /// Fails with [`Error::UnansweredToolUses`] before calling the model if the history ends with
    /// tool uses that [`dispatch`](Self::dispatch) has not answered.
    pub async fn call(&mut self, request: Request) -> Result<Outcome> {
        self.check_answered()?;
        let turn = self.cx.inner.turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let agent = self.cx.agent_id();
        self.cx.telemetry(TurnStarted { agent, turn });

        let req = ModelCallReq { request, provider: self.provider.clone(), cx: self.cx.clone() };
        let outcome = self.model_chain.clone().run(req).await?;

        self.append(outcome.message.clone()).await?;
        for tu in outcome.tool_uses() {
            self.cx.telemetry(ToolCallRequested {
                agent,
                id: tu.id.clone(),
                name: tu.name.clone(),
            });
        }
        self.publish_snapshot();
        self.cx.telemetry(TurnCompleted { agent, turn, stop: outcome.stop.clone() });
        Ok(outcome)
    }

    /// Answer the [unanswered tool uses](Self::unanswered_tool_uses): run them concurrently
    /// through the tool chain, at most [`RuntimeConfig::max_tool_concurrency`] at a time, and
    /// append one tool message holding a result for every call, in call order, failed calls
    /// included. Does nothing when every tool use is answered.
    ///
    /// If the agent is cancelled meanwhile, in-flight calls are aborted and each call without a
    /// result gets an error result reading `cancelled`; the message is still appended, then this
    /// returns [`Error::Cancelled`].
    pub async fn dispatch(&mut self) -> Result<()> {
        let calls = self.unanswered_tool_uses();
        if calls.is_empty() {
            return Ok(());
        }
        let cancel = self.cx.cancel_token();
        let semaphore =
            Arc::new(tokio::sync::Semaphore::new(self.config.max_tool_concurrency.get()));
        let mut join_set: JoinSet<Result<Content>> = JoinSet::new();
        let mut call_of_task: HashMap<tokio::task::Id, usize> = HashMap::new();
        let mut results: Vec<Option<ToolResult>> = calls.iter().map(|_| None).collect();
        let mut cancelled = false;

        for (index, call) in calls.iter().enumerate() {
            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                permit = semaphore.clone().acquire_owned() => {
                    permit.expect("the dispatch semaphore is never closed")
                }
            };
            let chain = self.tool_chain.clone();
            let invoke = ToolInvoke {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.input.clone(),
                tools: self.tools.clone(),
                cx: self.cx.clone(),
            };
            let task = join_set.spawn(async move {
                let _permit = permit;
                match AssertUnwindSafe(chain.run(invoke)).catch_unwind().await {
                    Ok(result) => result,
                    Err(panic) => Err(Error::Tool(panic_message(&panic))),
                }
            });
            call_of_task.insert(task.id(), index);
        }

        while !cancelled {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => cancelled = true,
                joined = join_set.join_next_with_id() => match joined {
                    None => break,
                    Some(joined) => self.record_result(&calls, &call_of_task, &mut results, joined),
                },
            }
        }
        if cancelled {
            join_set.abort_all();
            while let Some(joined) = join_set.join_next_with_id().await {
                if !matches!(&joined, Err(e) if e.is_cancelled()) {
                    self.record_result(&calls, &call_of_task, &mut results, joined);
                }
            }
        }

        let tool_results: Content = calls
            .iter()
            .zip(results)
            .map(|(call, result)| {
                let result = result.unwrap_or_else(|| {
                    self.cx.telemetry(ToolCallCompleted {
                        agent: self.cx.agent_id(),
                        id: call.id.clone(),
                        is_error: true,
                    });
                    ToolResult {
                        id: call.id.clone(),
                        content: vec![Box::new(Text { text: "cancelled".into() })],
                        is_error: true,
                    }
                });
                Box::new(result) as Box<dyn crate::content::Block>
            })
            .collect();
        self.push(Message::tool_results(tool_results)).await?;
        if cancelled { Err(Error::Cancelled) } else { Ok(()) }
    }

    /// Store the result of a finished tool task in its call's slot. A task that failed to join
    /// yields an error result for its call.
    fn record_result(
        &self,
        calls: &[ToolUse],
        call_of_task: &HashMap<tokio::task::Id, usize>,
        results: &mut [Option<ToolResult>],
        joined: std::result::Result<(tokio::task::Id, Result<Content>), JoinError>,
    ) {
        let (task, result) = match joined {
            Ok((task, result)) => (task, result),
            Err(e) => (e.id(), Err(Error::Tool(format!("tool task failed: {e}")))),
        };
        let index = call_of_task[&task];
        let id = calls[index].id.clone();
        let (content, is_error) = match result {
            Ok(content) => (content, false),
            Err(e) => (vec![Box::new(Text { text: e.to_string() }) as Box<_>], true),
        };
        self.cx.telemetry(ToolCallCompleted {
            agent: self.cx.agent_id(),
            id: id.clone(),
            is_error,
        });
        results[index] = Some(ToolResult { id, content, is_error });
    }

    /// Next signal from this agent's inbox, waiting for one. Fails with [`Error::Closed`] once
    /// the inbox is closed and drained, and with [`Error::Cancelled`] if the agent is cancelled
    /// first.
    pub async fn next_signal(&mut self) -> Result<Signal> {
        tokio::select! {
            biased;
            _ = self.cx.inner.scope.token.cancelled() => Err(Error::Cancelled),
            signal = self.inbox.recv() => signal.ok_or(Error::Closed),
        }
    }

    /// Next queued signal, without waiting.
    pub fn try_signal(&mut self) -> Option<Signal> {
        self.inbox.try_recv()
    }
}

pub(crate) async fn run_provider_stream(
    provider: Arc<dyn Provider>,
    request: Request,
    cancel: tokio_util::sync::CancellationToken,
    mut on_text: impl FnMut(String) + Send,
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
                    ProviderEvent::Delta(Delta::Text(t)) => on_text(t),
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

pub(crate) fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "tool panicked".to_string()
    }
}
