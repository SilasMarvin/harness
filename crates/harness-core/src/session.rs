use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use futures::StreamExt;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::task::JoinSet;

use crate::cancel::CancelCause;
use crate::config::RuntimeConfig;
use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::content::Text;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::content::clone_content;
use crate::context::Cx;
use crate::error::Error;
use crate::error::Result;
use crate::event::MessageAppended;
use crate::event::ModelCallCompleted;
use crate::event::ModelCallFailed;
use crate::event::ModelCallStarted;
use crate::event::ToolCallCompleted;
use crate::event::ToolCallRequested;
use crate::mailbox::Inbox;
use crate::mailbox::Signal;
use crate::middleware::ContextUpdate;
use crate::middleware::ContextUpdateReq;
use crate::middleware::LastReply;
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
///
/// The methods that journal (`push`, `call`, `commit`, `step`, `dispatch`, `build_request`,
/// `checkpoint_context`) are not cancel-safe while they write: a write that has started completes
/// even if the future is dropped, as under a timeout, but the history is not updated. A journal
/// error is treated the same way, since the failed write may still have committed. Either way,
/// every later call that journals or samples fails with [`Error::Journal`] rather than let the
/// history and the journal diverge; resume the agent to continue from its journal.
pub struct Session {
    pub(crate) cx: Cx,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) params: ModelParams,
    pub(crate) tools: Arc<ToolSet>,
    pub(crate) context_chain: Next<ContextUpdate>,
    pub(crate) model_chain: Next<ModelCall>,
    pub(crate) tool_chain: Next<ToolCall>,
    pub(crate) history: Vec<Arc<Message>>,
    pub(crate) inbox: Inbox,
    pub(crate) snapshot_tx: watch::Sender<HistorySnapshot>,
    pub(crate) config: Arc<RuntimeConfig>,
    /// The latest reply appended; see [`last_reply`](Self::last_reply).
    pub(crate) last_reply: Option<LastReply>,
    /// Replies [`sample`](Self::sample) drew from a request holding the whole history, with the
    /// history's length then, so [`commit`](Self::commit) can tell whether their usage measures
    /// it. Cleared by every append.
    pub(crate) measured_samples: std::sync::Mutex<Vec<(Arc<Message>, usize)>>,
    /// An append is being journaled. Still set when a session method is called, it means an
    /// earlier write was dropped or failed, so the journal may differ from the history.
    pub(crate) appending: bool,
}

/// A copy of an agent's history, published by its session after every append.
#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    /// The history.
    pub messages: Vec<Arc<Message>>,
    /// The agent's turn counter, [`Cx::turn`].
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
    pub async fn push(&mut self, message: impl Into<Arc<Message>>) -> Result<()> {
        let message = message.into();
        if message.role != Role::Tool {
            self.check_answered()?;
        }
        self.append(message, None).await?;
        self.publish_snapshot();
        Ok(())
    }

    /// Durably replace the history the model sees with `replacement`, recorded as a
    /// [`ContextCheckpoint`](crate::ContextCheckpoint). The journal keeps every original record,
    /// and the turn counter is unchanged. A resume replays from the newest checkpoint.
    ///
    /// Core checks only structure: every tool use in `replacement` must be answered, a non-empty
    /// history cannot become empty, a history ending in a model reply must still end in an
    /// assistant message, and `replacement` cannot hold more assistant messages than the agent
    /// has had turns. Which messages to keep is up to the caller. Fails with
    /// [`Error::UnansweredToolUses`] while the current history has unanswered tool uses; a
    /// rejected replacement leaves the session unchanged.
    ///
    /// The checkpoint is journaled before the history changes. A journal error, or dropping the
    /// future mid-write, leaves the session refusing further work, as for any append.
    pub async fn checkpoint_context(&mut self, replacement: Vec<Arc<Message>>) -> Result<()> {
        self.check_consistent()?;
        self.check_answered()?;
        let ends_with_reply = self.ends_with_reply();
        // The reply the history ends with, which must stay a reply at the end.
        let final_reply = self.last_reply.as_ref().filter(|_| ends_with_reply).map(|r| &r.outcome);
        let last_stop = final_reply.map(|o| o.stop.clone());
        crate::checkpoint::validate(&self.history, &replacement, last_stop.as_ref())?;
        if replacement.iter().filter(|m| m.role == Role::Assistant).count()
            > self.cx.turn() as usize
        {
            return Err(Error::Policy(
                "checkpoint contains more assistant messages than lifetime turns".into(),
            ));
        }
        let event = crate::ContextCheckpoint {
            agent: self.cx.agent_id(),
            version: 1,
            lineage: self.cx.lineage().clone(),
            messages: replacement.clone(),
            turn: self.cx.turn(),
            last_usage: final_reply.map(|o| o.usage),
            last_stop,
        };
        self.appending = true;
        self.cx.inner.writer.record(&self.cx.inner.rt, vec![Arc::new(event)]).await?;
        if let Some(reply) = &mut self.last_reply {
            if ends_with_reply {
                reply.outcome.message = replacement.last().expect("validated non-empty").clone();
            }
            reply.measures_context = false;
        }
        self.history = replacement;
        self.appending = false;
        self.publish_snapshot();
        Ok(())
    }

    /// Journal and append `message`, with `reply` when it is a model reply. An assistant message
    /// advances the lifetime turn counter.
    async fn append(&mut self, message: Arc<Message>, reply: Option<LastReply>) -> Result<()> {
        self.check_consistent()?;
        let next_turn = if message.role == Role::Assistant {
            Some(
                self.cx
                    .turn()
                    .checked_add(1)
                    .ok_or_else(|| Error::Policy("turn counter exhausted".into()))?,
            )
        } else {
            None
        };
        let agent = self.cx.agent_id();
        let event = Arc::new(MessageAppended {
            agent,
            message: message.clone(),
            usage: reply.as_ref().map(|r| r.outcome.usage),
            stop: reply.as_ref().map(|r| r.outcome.stop.clone()),
        });
        self.appending = true;
        let recorded = self.cx.inner.writer.record(&self.cx.inner.rt, vec![event]).await;
        recorded?;
        self.appending = false;
        self.measured_samples.lock().expect("measured samples").clear();
        if reply.is_some() {
            self.last_reply = reply;
        }
        if let Some(turn) = next_turn {
            self.cx.inner.turn.store(turn, std::sync::atomic::Ordering::SeqCst);
        }
        self.history.push(message);
        Ok(())
    }

    fn publish_snapshot(&self) {
        let snap = HistorySnapshot { messages: self.history.clone(), turn: self.cx.turn() };
        let _ = self.snapshot_tx.send(snap);
    }

    /// A request for the whole history, with the agent's tools and model params: the only way
    /// to build one. It first runs the agent's context middleware ([`ContextUpdate`]) over the
    /// history and, if the result differs, checkpoints it with
    /// [`checkpoint_context`](Self::checkpoint_context), so the request reflects any compaction.
    /// With no context layers it changes nothing.
    ///
    /// Call it outside any timeout or race: dropping it while the checkpoint is being written has
    /// the same effect as dropping `checkpoint_context`. A middleware error leaves the history
    /// unchanged. Fails with [`Error::UnansweredToolUses`] while tool uses are unanswered.
    pub async fn build_request(&mut self) -> Result<Request> {
        self.check_consistent()?;
        self.check_answered()?;
        let input = ContextUpdateReq {
            messages: self.history.clone(),
            last_reply: self.last_reply.clone(),
            cx: self.cx.clone(),
        };
        let replacement = self.context_chain.clone().run(input).await?;
        if replacement.len() != self.history.len()
            || !replacement.iter().zip(&self.history).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            let proposed = serde_json::to_value(&replacement)
                .map_err(|e| Error::Policy(format!("invalid context proposal: {e}")))?;
            let current = serde_json::to_value(&self.history)
                .map_err(|e| Error::Policy(format!("invalid current context: {e}")))?;
            if proposed != current {
                self.checkpoint_context(replacement).await?;
            }
        }
        Ok(Request {
            messages: self.history.clone(),
            tools: self.tools.specs().to_vec(),
            params: self.params.clone(),
        })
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

    /// The latest reply that [`call`](Self::call) or [`commit`](Self::commit) appended, in this run
    /// or, for a resumed agent, before it, even when other messages have followed it. An
    /// assistant message added with [`push`](Self::push) is not a reply. When the reply's message
    /// is the history's last message, its stop reason tells a policy resuming an agent a finished
    /// answer from one cut short.
    pub fn last_reply(&self) -> Option<&LastReply> {
        self.last_reply.as_ref()
    }

    /// Whether the history's last message is the latest reply.
    fn ends_with_reply(&self) -> bool {
        match (&self.last_reply, self.history.last()) {
            (Some(reply), Some(last)) => Arc::ptr_eq(&reply.outcome.message, last),
            _ => false,
        }
    }

    /// Fails with [`Error::Journal`] if an earlier write failed or was dropped before it finished.
    fn check_consistent(&self) -> Result<()> {
        if self.appending {
            return Err(Error::Journal(
                "an earlier journal write failed or was dropped, so the journal and the history \
                 may differ; resume the agent from its journal"
                    .into(),
            ));
        }
        Ok(())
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
    /// with the call's usage first, before this returns, and that append advances the turn
    /// counter. A call that fails or is cancelled appends nothing and counts no turn.
    ///
    /// Fails with [`Error::UnansweredToolUses`] before calling the model if the history ends with
    /// tool uses that [`dispatch`](Self::dispatch) has not answered.
    pub async fn call(&mut self, request: Request) -> Result<Outcome> {
        self.check_consistent()?;
        self.check_answered()?;
        let turn = Some(
            self.cx
                .turn()
                .checked_add(1)
                .ok_or_else(|| Error::Policy("turn counter exhausted".into()))?,
        );
        let measured = holds_history(&request, &self.history);
        let (cx, call) = self.cx.for_call();
        self.started(call, turn);
        let result = match self.run_model_chain(request, cx).await {
            Ok(outcome) => self.append_reply(&outcome, measured).await.map(|()| outcome),
            Err(e) => Err(e),
        };
        self.ended(call, turn, &result);
        result
    }

    /// Append the reply of a [`sample`](Self::sample) as [`call`](Self::call) appends its own:
    /// journaled with the sample's usage and stop reason, completing a turn, and announcing its
    /// tool uses. The sample's [`ModelCallCompleted`] already reported the call.
    ///
    /// Fails with [`Error::UnansweredToolUses`] if the history ends with unanswered tool uses.
    pub async fn commit(&mut self, outcome: &Outcome) -> Result<()> {
        self.check_answered()?;
        let measured = self
            .measured_samples
            .lock()
            .expect("measured samples")
            .iter()
            .any(|(m, len)| Arc::ptr_eq(m, &outcome.message) && *len == self.history.len());
        self.append_reply(outcome, measured).await
    }

    /// `measured`: the request that produced `outcome` held the whole history.
    async fn append_reply(&mut self, outcome: &Outcome, measured: bool) -> Result<()> {
        let usage = outcome.usage;
        let reply = LastReply {
            outcome: outcome.clone(),
            measures_context: measured && usage.total_input() + usage.output_tokens > 0,
        };
        self.append(outcome.message.clone(), Some(reply)).await?;
        for tu in outcome.tool_uses() {
            self.cx.telemetry(ToolCallRequested {
                agent: self.cx.agent_id(),
                tool_use: tu.id.clone(),
                name: tu.name.clone(),
                input: tu.input.clone(),
            });
        }
        self.publish_snapshot();
        Ok(())
    }

    /// One model call through the model chain, as [`call`](Self::call) makes, whose reply is
    /// returned but not appended: the history, the journal, and the turn counter are unchanged.
    /// Middleware runs as for any call, so limits still apply and usage is still counted, and
    /// [`ModelCallCompleted`] reports it. For drawing several candidate replies, concurrently if
    /// wanted, or validating a reply before keeping it; append a kept reply with
    /// [`commit`](Self::commit).
    ///
    /// Unlike `call`, it does not require every tool use in `request` to be answered: the
    /// request need not be the history.
    pub async fn sample(&self, request: Request) -> Result<Outcome> {
        self.check_consistent()?;
        let measured = holds_history(&request, &self.history).then_some(self.history.len());
        let (cx, call) = self.cx.for_call();
        self.started(call, None);
        let result = self.run_model_chain(request, cx).await;
        self.ended(call, None, &result);
        if let (Ok(outcome), Some(len)) = (&result, measured) {
            let mut samples = self.measured_samples.lock().expect("measured samples");
            samples.push((outcome.message.clone(), len));
        }
        result
    }

    fn started(&self, call: u64, turn: Option<u32>) {
        self.cx.telemetry(ModelCallStarted { agent: self.cx.agent_id(), call, turn });
    }

    fn ended(&self, call: u64, turn: Option<u32>, result: &Result<Outcome>) {
        let agent = self.cx.agent_id();
        match result {
            Ok(outcome) => {
                let (stop, usage) = (outcome.stop.clone(), outcome.usage);
                self.cx.telemetry(ModelCallCompleted { agent, call, turn, stop, usage });
            }
            Err(e) => {
                self.cx.telemetry(ModelCallFailed { agent, call, turn, error: e.to_string() })
            }
        }
    }

    /// Runs the model chain with `cx`, failing with [`Error::Cancelled`] as soon as the agent is
    /// cancelled, whatever the middleware is waiting on.
    async fn run_model_chain(&self, request: Request, cx: Cx) -> Result<Outcome> {
        let cancel = self.cx.cancel_token();
        let req = ModelCallReq { request, provider: self.provider.clone(), cx };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            outcome = self.model_chain.clone().run(req) => outcome,
        }
    }

    /// Answer the [unanswered tool uses](Self::unanswered_tool_uses): run them concurrently
    /// through the complete tool chain, at most [`RuntimeConfig::max_tool_concurrency`] at a
    /// time. Append each result in observed completion order as its own tool message, failed
    /// calls included. Does nothing when every tool use is answered.
    ///
    /// Cancellation aborts and drains in-flight calls and settles owned agents. Calls without a
    /// result get `cancelled`, or `interrupted` on shutdown or fatal failure. A failed journal
    /// append stops further writes; resume repairs only calls the journal left unanswered.
    pub async fn dispatch(&mut self) -> Result<()> {
        self.check_consistent()?;
        let calls = self.unanswered_tool_uses();
        if calls.is_empty() {
            return Ok(());
        }
        let cancel = self.cx.cancel_token();
        let concurrency = self.config.max_tool_concurrency.get();
        let mut join_set: JoinSet<Result<Content>> = JoinSet::new();
        let mut call_of_task: HashMap<tokio::task::Id, usize> = HashMap::new();
        let mut answered = vec![false; calls.len()];
        let mut next_call = 0;
        let mut cancelled = false;
        let mut ownership = Vec::new();
        let mut failures = Vec::new();

        loop {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            while next_call < calls.len() && join_set.len() < concurrency {
                let index = next_call;
                let call = &calls[index];
                let chain = self.tool_chain.clone();
                let invoke = ToolInvoke {
                    id: call.id.clone(),
                    parent_id: None,
                    name: call.name.clone(),
                    input: call.input.clone(),
                    tools: self.tools.clone(),
                    cx: self
                        .cx
                        .for_tool_use(&call.id)
                        .with_tool_invoker(chain.clone(), self.tools.clone()),
                };
                ownership.push(invoke.cx.clone());
                let task = join_set.spawn(async move {
                    match AssertUnwindSafe(chain.run(invoke)).catch_unwind().await {
                        Ok(result) => result,
                        Err(panic) => {
                            Err(Error::Tool(format!("tool panicked: {}", panic_message(&panic))))
                        }
                    }
                });
                call_of_task.insert(task.id(), index);
                next_call += 1;
            }
            let joined = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
                joined = join_set.join_next_with_id() => joined,
            };
            let Some(joined) = joined else { break };
            self.record_result(&calls, &call_of_task, &mut answered, &mut failures, joined).await;
            if !failures.is_empty() {
                break;
            }
        }
        if cancelled || !failures.is_empty() {
            join_set.abort_all();
            while let Some(joined) = join_set.join_next_with_id().await {
                if !matches!(&joined, Err(e) if e.is_cancelled()) {
                    self.record_result(&calls, &call_of_task, &mut answered, &mut failures, joined)
                        .await;
                }
            }
        }

        for cx in ownership {
            if let Err(error) = cx.settle_owned_agents().await {
                failures.push(error);
            }
        }

        let stopped = match self.cx.cancel_cause() {
            Some(CancelCause::ShutDown) => "interrupted",
            Some(CancelCause::Cancelled) => "cancelled",
            None if !failures.is_empty() => "interrupted",
            None => "cancelled",
        };
        // An uncertain write poisons this session. Its journal, rather than this in-memory
        // bitmap, decides which calls need repair on resume.
        if !self.appending {
            for (call, answered) in calls.iter().zip(answered) {
                if !answered {
                    let content: Content = vec![Box::new(Text { text: stopped.into() })];
                    let result = ToolResult { id: call.id.clone(), content, is_error: true };
                    if let Err(error) = self.append_tool_result(call, result).await {
                        failures.push(error);
                        break;
                    }
                }
            }
        }
        match dispatch_failure(failures) {
            Some(error) => Err(error),
            None if cancelled => Err(Error::Cancelled),
            None => Ok(()),
        }
    }

    /// Append the complete middleware outcome of a joined task. Fatal errors also stop dispatch;
    /// they are never converted into a successful agent continuation.
    async fn record_result(
        &mut self,
        calls: &[ToolUse],
        call_of_task: &HashMap<tokio::task::Id, usize>,
        answered: &mut [bool],
        failures: &mut Vec<Error>,
        joined: std::result::Result<(tokio::task::Id, Result<Content>), JoinError>,
    ) {
        let (task, result) = match joined {
            Ok((task, result)) => (task, result),
            Err(e) => (e.id(), Err(Error::Tool(format!("tool task failed: {e}")))),
        };
        let index = call_of_task[&task];
        let (content, is_error) = match result {
            Err(Error::Cancelled) if self.cx.cancel_token().is_cancelled() => return,
            Ok(content) => (content, false),
            Err(e) => {
                if matches!(e, Error::Journal(_) | Error::ShutDown) {
                    failures.push(e.clone());
                }
                (vec![Box::new(Text { text: tool_error_text(e) }) as Box<_>], true)
            }
        };
        if !self.appending {
            let result = ToolResult { id: calls[index].id.clone(), content, is_error };
            match self.append_tool_result(&calls[index], result).await {
                Ok(()) => answered[index] = true,
                Err(error) => failures.push(error),
            }
        }
    }

    async fn append_tool_result(&mut self, call: &ToolUse, result: ToolResult) -> Result<()> {
        let completed = ToolCallCompleted {
            agent: self.cx.agent_id(),
            tool_use: call.id.clone(),
            name: call.name.clone(),
            content: clone_content(&result.content),
            is_error: result.is_error,
        };
        self.push(Message::tool_results(vec![Box::new(result)])).await?;
        self.cx.telemetry(completed);
        Ok(())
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

fn dispatch_failure(failures: Vec<Error>) -> Option<Error> {
    if failures.iter().any(|error| matches!(error, Error::Journal(_))) {
        let messages = failures.iter().map(ToString::to_string).collect::<Vec<_>>();
        Some(Error::Journal(messages.join("; ")))
    } else {
        failures.into_iter().next()
    }
}

/// What the model is shown for a failed tool call: an [`Error::Tool`]'s message as written, and
/// any other error's full description.
fn tool_error_text(e: Error) -> String {
    match e {
        Error::Tool(message) => message,
        other => other.to_string(),
    }
}

pub(crate) async fn run_provider_stream(
    provider: Arc<dyn Provider>,
    request: Request,
    cancel: tokio_util::sync::CancellationToken,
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

pub(crate) fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "tool panicked".to_string()
    }
}

/// Whether `request` holds every message of `history`, as the same messages and in order, with
/// anything else around them.
fn holds_history(request: &Request, history: &[Arc<Message>]) -> bool {
    let mut remaining = history.iter().peekable();
    for message in &request.messages {
        if remaining.peek().is_some_and(|h| Arc::ptr_eq(h, message)) {
            remaining.next();
        }
    }
    remaining.peek().is_none()
}
