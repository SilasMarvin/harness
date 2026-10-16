use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;

use futures::stream::BoxStream;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::content::Content;
use crate::content::Message;
use crate::content::Role;
use crate::content::Text;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::content::clone_content;
use crate::content::text_content;
use crate::cx::Cx;
use crate::error::CancelCause;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::event::AgentInterrupted;
use crate::event::DeliveryDropped;
use crate::event::DropReason;
use crate::event::MessageAppended;
use crate::event::ModelCallCompleted;
use crate::event::ModelCallFailed;
use crate::event::ModelCallStarted;
use crate::event::ToolCallCompleted;
use crate::event::ToolCallOrigin;
use crate::event::ToolCallStarted;
use crate::interrupt::Work;
use crate::journal::Record;
use crate::mailbox::Delivery;
use crate::mailbox::Inbox;
use crate::middleware::ContextUpdate;
use crate::middleware::ContextUpdateReq;
use crate::middleware::ModelCall;
use crate::middleware::ModelCallReq;
use crate::middleware::Next;
use crate::middleware::ToolCallReq;
use crate::provider::ModelParams;
use crate::provider::ModelRequest;
use crate::provider::Provider;
use crate::provider::StopReason;
use crate::provider::ToolChoice;
use crate::provider::Usage;
use crate::router::AGENT_TASK;
use crate::subscription::Event;
use crate::terminal::run_tool_chain;
use crate::tool::ToolSet;
use crate::tool::ToolValue;

/// An agent's running state, driven by its [`Policy`](crate::Policy): its history, model and tool
/// chains, and inbox.
///
/// The history is always valid provider input: [`call`](Self::call) refuses to run while tool
/// uses are unanswered, and [`push`](Self::push) refuses anything but a tool message then.
///
/// The methods that journal (`push`, `call`, `step`, `dispatch`, `build_request`,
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
    pub(crate) history: Vec<Arc<Message>>,
    /// See [`restored_len`](Self::restored_len).
    pub(crate) restored: usize,
    pub(crate) inbox: Inbox,
    pub(crate) snapshot_tx: watch::Sender<HistorySnapshot>,
    /// The latest reply appended; see [`last_reply`](Self::last_reply).
    pub(crate) last_reply: Option<LastReply>,
    /// An append is being journaled. Still set when a session method is called, it means an
    /// earlier write was dropped or failed, so the journal may differ from the history.
    pub(crate) appending: bool,
    /// See [`is_interrupted`](Self::is_interrupted).
    pub(crate) interrupted: bool,
}

/// A message an interrupt left in the history: a `cancelled` tool result, or a cut-off reply.
pub(crate) struct Left {
    message: Arc<Message>,
    /// The stop reason of a cut-off reply.
    stop: Option<StopReason>,
    /// The tool call a tool result completes.
    completed: Option<ToolCallCompleted>,
}

/// A copy of an agent's history, published by its session after every append.
#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    /// The history, as [`Session::history`] returns it.
    pub history: Vec<Arc<Message>>,
    /// The agent's turn counter, [`Cx::turn`].
    pub turn: u32,
}

impl Session {
    /// This agent's [`Cx`]: its view of the runtime.
    pub fn cx(&self) -> &Cx {
        &self.cx
    }

    /// The agent's history.
    pub fn history(&self) -> &[Arc<Message>] {
        &self.history
    }

    /// How many messages at the head of the history the agent was spawned with came from its
    /// journal: the resumed history, plus the message answering the tool uses it left unanswered,
    /// with changed [`instructions`](crate::Agent::instructions) applied. The messages after
    /// them, if any, are the seed this spawn brought. 0 for an agent that was
    /// not resumed. Fixed at spawn: a context checkpoint does not change it.
    pub fn restored_len(&self) -> usize {
        self.restored
    }

    /// Every journal record of this agent that has not been removed, in sequence order, as
    /// [`Journal::load`](crate::Journal::load) returns them: those of earlier runs, before a
    /// resume, and of this one. A policy reads back the custom events it recorded with
    /// [`Cx::record`] with [`Record::custom`]. Empty with a [`NoopJournal`](crate::NoopJournal).
    pub fn records(&self) -> BoxStream<'static, Result<Record>> {
        self.cx.inner.rt.journal().load(self.cx.agent_id())
    }

    /// The agent's tools.
    pub fn tools(&self) -> &Arc<ToolSet> {
        &self.tools
    }

    /// Whether the agent's latest work ended in an interrupt that a session call reported, and
    /// nothing has been appended to the history since. It becomes true when the interrupt is
    /// journaled and false at the next append. A resumed agent reads it from its journal, and a
    /// resume that brings a seed clears it.
    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    /// Append `message` to the history. Returns once the message is journaled; a failed write is an
    /// [`Error::Journal`] and leaves the history unchanged.
    ///
    /// Fails with [`Error::UnansweredToolUses`] if the history ends with unanswered tool uses and
    /// `message` is not a [`Role::Tool`] message.
    pub async fn push(&mut self, message: impl Into<Arc<Message>>) -> Result<()> {
        let message = message.into();
        if message.role != Role::Tool {
            self.check_answered()?;
        }
        self.record_interrupts(Vec::new()).await?;
        self.append(message, None).await?;
        self.publish_snapshot();
        Ok(())
    }

    /// Durably replace the history the model sees with `replacement`, recorded as a
    /// [`ContextCheckpoint`](crate::event::ContextCheckpoint). The journal keeps every original
    /// record, and the turn counter is unchanged. A resume replays from the newest checkpoint.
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
    ///
    /// A policy can rewind with it: drop a failed attempt and continue from an earlier point.
    /// Since a history ending in a model reply must still end in an assistant message, append the
    /// message that should follow the rewind first, then checkpoint the kept prefix followed by
    /// that message:
    ///
    /// ```
    /// # use std::sync::Arc;
    /// # use harness_core::Message;
    /// # use harness_core::Result;
    /// # use harness_core::Session;
    /// async fn rewind(session: &mut Session, keep: usize) -> Result<()> {
    ///     let note = Arc::new(Message::user("That approach failed. Try another."));
    ///     session.push(note.clone()).await?;
    ///     let mut kept = session.history()[..keep].to_vec();
    ///     kept.push(note);
    ///     session.checkpoint_context(kept).await
    /// }
    /// ```
    pub async fn checkpoint_context(&mut self, replacement: Vec<Arc<Message>>) -> Result<()> {
        self.check_consistent()?;
        self.check_answered()?;
        self.record_interrupts(Vec::new()).await?;
        let ends_with_reply = self.ends_with_reply();
        // The reply the history ends with, which must stay a reply at the end.
        let final_reply = self.last_reply.as_ref().filter(|_| ends_with_reply).map(|r| &r.outcome);
        let last_stop = final_reply.map(|o| o.stop.clone());
        crate::checkpoint::validate(&self.history, &replacement, last_stop.as_ref())?;
        if replacement.iter().filter(|m| m.role == Role::Assistant).count()
            > self.cx.turn() as usize
        {
            return Err(Error::Failed(
                "checkpoint contains more assistant messages than lifetime turns".into(),
            ));
        }
        let event = crate::event::ContextCheckpoint {
            agent: self.cx.agent_id(),
            version: crate::event::ContextCheckpoint::VERSION,
            lineage: self.cx.lineage().clone(),
            messages: replacement.clone(),
            turn: self.cx.turn(),
            last_usage: final_reply.map(|o| o.usage),
            last_stop,
            interrupted: self.interrupted,
        };
        self.appending = true;
        self.cx.inner.writer.record(&self.cx.inner.rt, vec![Arc::new(event.into())]).await?;
        // A resume restores the reply only from a checkpoint ending in it, so a live session keeps
        // it on the same terms.
        if ends_with_reply {
            let reply = self.last_reply.as_mut().expect("the history ends with it");
            reply.outcome.message = replacement.last().expect("validated non-empty").clone();
            reply.measures_context = false;
        } else {
            self.last_reply = None;
        }
        self.history = replacement;
        self.appending = false;
        self.publish_snapshot();
        Ok(())
    }

    /// Journal and append `message`, with `reply` and its call's completion, journaled in the same
    /// append, when it is a model reply. An assistant message advances the lifetime turn counter.
    async fn append(
        &mut self,
        message: Arc<Message>,
        reply: Option<(LastReply, ModelCallCompleted)>,
    ) -> Result<()> {
        self.check_consistent()?;
        let next_turn = if message.role == Role::Assistant {
            Some(
                self.cx
                    .turn()
                    .checked_add(1)
                    .ok_or_else(|| Error::Failed("turn counter exhausted".into()))?,
            )
        } else {
            None
        };
        let (reply, completed) = reply.unzip();
        let agent = self.cx.agent_id();
        let mut events = vec![Arc::new(Event::from(MessageAppended {
            agent,
            message: message.clone(),
            usage: reply.as_ref().map(|r| r.outcome.usage),
            stop: reply.as_ref().map(|r| r.outcome.stop.clone()),
        }))];
        events.extend(completed.map(|completed| Arc::new(Event::from(completed))));
        self.appending = true;
        let recorded = self.cx.inner.writer.record(&self.cx.inner.rt, events).await;
        recorded?;
        self.appending = false;
        self.interrupted = false;
        if reply.is_some() {
            self.last_reply = reply;
        }
        if let Some(turn) = next_turn {
            self.cx.inner.turn.store(turn, std::sync::atomic::Ordering::SeqCst);
        }
        self.history.push(message);
        Ok(())
    }

    /// Journal the interrupts reported and not yet journaled, after `left`, in one append: for
    /// each, its note as a user message if it has one, then an [`AgentInterrupted`] event. Without
    /// `left`, the interrupts wait while tool uses are unanswered, so a note never comes between
    /// a tool use and its results.
    pub(crate) async fn record_interrupts(&mut self, left: Vec<Left>) -> Result<()> {
        let interrupts = self.cx.inner.interrupts.clone();
        if left.is_empty() && (!interrupts.has_reported() || self.check_answered().is_err()) {
            return Ok(());
        }
        self.check_consistent()?;
        let agent = self.cx.agent_id();
        let mut turn = self.cx.turn();
        let mut appended = Vec::new();
        let mut events: Vec<Arc<Event>> = Vec::new();
        let mut reply = None;
        let mut completed = Vec::new();
        for left in left {
            if left.message.role == Role::Assistant {
                turn = turn
                    .checked_add(1)
                    .ok_or_else(|| Error::Failed("turn counter exhausted".into()))?;
            }
            if let Some(stop) = &left.stop {
                let outcome = Outcome::new(left.message.clone(), stop.clone(), Usage::default());
                reply = Some(LastReply { outcome, measures_context: false });
            }
            let message = left.message.clone();
            events.push(Arc::new(
                MessageAppended { agent, message, usage: None, stop: left.stop }.into(),
            ));
            appended.push(left.message);
            completed.extend(left.completed);
        }
        let reported = interrupts.take_reported();
        let interrupted = !reported.is_empty();
        for note in reported {
            if let Some(note) = &note {
                let message = Arc::new(Message::new(Role::User, clone_content(note)));
                let event =
                    MessageAppended { agent, message: message.clone(), usage: None, stop: None };
                events.push(Arc::new(event.into()));
                appended.push(message);
            }
            events.push(Arc::new(AgentInterrupted { agent, note: note.is_some() }.into()));
        }
        self.appending = true;
        self.cx.inner.writer.record(&self.cx.inner.rt, events).await?;
        self.appending = false;
        self.history.extend(appended);
        self.cx.inner.turn.store(turn, std::sync::atomic::Ordering::SeqCst);
        if reply.is_some() {
            self.last_reply = reply;
        }
        self.interrupted = interrupted;
        self.publish_snapshot();
        for completed in completed {
            self.cx.telemetry(completed);
        }
        Ok(())
    }

    fn publish_snapshot(&self) {
        let snap = HistorySnapshot { history: self.history.clone(), turn: self.cx.turn() };
        let _ = self.snapshot_tx.send(snap);
    }

    /// A request for the whole history, with the agent's tools and model params: the only way
    /// to build a request for the history that runs context middleware. It first runs the agent's
    /// context middleware ([`ContextUpdate`]) over the history and, if the result differs,
    /// checkpoints it with [`checkpoint_context`](Self::checkpoint_context), so the request
    /// reflects any compaction. With no context layers it changes nothing.
    ///
    /// Sub-agents the context middleware spawned are cancelled once the chain returns, and this
    /// waits for them. Call it outside any timeout or race: dropping it while the checkpoint is
    /// being written has the same effect as dropping `checkpoint_context`. A middleware error
    /// leaves the history unchanged. Fails with [`Error::UnansweredToolUses`] while tool uses are
    /// unanswered. Stops the middleware and fails with [`Error::Cancelled`] as soon as the agent
    /// is cancelled, and with [`Error::Interrupted`] as soon as it is interrupted, unless the
    /// checkpoint is already being written.
    pub async fn build_request(&mut self) -> Result<ModelRequest> {
        self.check_consistent()?;
        self.check_answered()?;
        self.record_interrupts(Vec::new()).await?;
        let work = self.cx.inner.interrupts.current();
        let call = work.token.child_token();
        let (cx, scope) = self.cx.clone().stopped_by(call.clone()).scoped();
        let input = ContextUpdateReq {
            history: self.history.clone(),
            last_reply: self.last_reply.clone(),
            cx,
        };
        let context = self.context_chain.clone().run(input);
        let replacement = self.until_stopped(&work, &call, context).await;
        scope.close().await;
        self.report(&work, &replacement);
        if let Err(Error::Interrupted) = replacement {
            self.record_interrupts(Vec::new()).await?;
        }
        let replacement = replacement?;
        if replacement.len() != self.history.len()
            || !replacement.iter().zip(&self.history).all(|(a, b)| Arc::ptr_eq(a, b))
        {
            let proposed = serde_json::to_value(&replacement)
                .map_err(|e| Error::Failed(format!("invalid context proposal: {e}")))?;
            let current = serde_json::to_value(&self.history)
                .map_err(|e| Error::Failed(format!("invalid current context: {e}")))?;
            if proposed != current {
                self.checkpoint_context(replacement).await?;
            }
        }
        Ok(ModelRequest {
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

    /// The tool results in the history that answer `outcome`'s tool uses, in tool-use order,
    /// however they were added: by [`dispatch`](Self::dispatch), including the `cancelled` and
    /// `unknown outcome` results it appends when stopped, or with [`push`](Self::push). A tool use
    /// not answered yet has no entry. Empty when `outcome`'s message is not in the history, as
    /// for a [`sample`](Self::sample).
    pub fn tool_results(&self, outcome: &Outcome) -> Vec<&ToolResult> {
        let Some(at) = self.history.iter().rposition(|m| Arc::ptr_eq(m, &outcome.message)) else {
            return Vec::new();
        };
        let results: Vec<&ToolResult> = self.history[at + 1..]
            .iter()
            .take_while(|m| m.role != Role::Assistant)
            .flat_map(|m| &m.content)
            .filter_map(|b| b.as_any().downcast_ref::<ToolResult>())
            .collect();
        outcome
            .tool_uses()
            .into_iter()
            .filter_map(|tu| results.iter().find(|r| r.id == tu.id).copied())
            .collect()
    }

    /// The latest reply that [`call`](Self::call) appended, in this run
    /// or, for a resumed agent, before it, even when other messages have followed it. A context
    /// checkpoint whose replacement does not end in the reply clears it. An assistant message
    /// added with [`push`](Self::push) is not a reply. When the reply's message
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

    /// One model call, then [`dispatch`](Self::dispatch) of the reply's tool uses, at most
    /// `max_concurrency` at a time, whatever the stop reason.
    pub async fn step(
        &mut self,
        request: ModelRequest,
        max_concurrency: NonZeroUsize,
    ) -> Result<Outcome> {
        let outcome = self.call(request).await?;
        self.dispatch(max_concurrency).await?;
        Ok(outcome)
    }

    /// One model call through the model chain. The reply is appended to the history, journaled
    /// with the call's usage and its [`ModelCallCompleted`] first, before this returns, and that
    /// append advances the turn counter. A call that fails or is cancelled appends nothing and
    /// counts no turn. An interrupted call fails with [`Error::Interrupted`] after appending the
    /// text it had streamed as a reply stopped [`StopReason::Interrupted`], which counts a turn,
    /// unless that text is empty or only whitespace. That reply is built from the latest attempt's
    /// text deltas, without the model middleware, and is journaled without usage or a
    /// [`ModelCallCompleted`].
    ///
    /// The tools `request` lets the model call bind the reply: [`dispatch`](Self::dispatch) runs
    /// only those of its tool uses. They are the tools `request` lists, none under
    /// [`ToolChoice::None`](crate::ToolChoice::None), and only the named one under
    /// [`ToolChoice::Named`](crate::ToolChoice::Named). A model-call middleware that changes the
    /// request's tools does not change them.
    ///
    /// Fails with [`Error::UnansweredToolUses`] before calling the model if the history ends with
    /// tool uses that [`dispatch`](Self::dispatch) has not answered.
    pub async fn call(&mut self, request: ModelRequest) -> Result<Outcome> {
        self.check_consistent()?;
        self.check_answered()?;
        self.record_interrupts(Vec::new()).await?;
        let turn = Some(
            self.cx
                .turn()
                .checked_add(1)
                .ok_or_else(|| Error::Failed("turn counter exhausted".into()))?,
        );
        let measured = holds_history(&request, &self.history);
        let (cx, call) = self.cx.for_call();
        let state = cx.call_state().cloned();
        self.started(call, turn);
        let result = match self.run_model_chain(request, cx).await {
            Ok(outcome) => {
                let completed = self.completed(call, turn, &outcome);
                self.append_reply(&outcome, measured, completed).await.map(|()| outcome)
            }
            Err(e) => Err(e),
        };
        self.ended(call, turn, &result);
        if let Err(Error::Interrupted) = result {
            let text = state.map(|state| state.take_streamed()).unwrap_or_default();
            let cut_off = (!text.trim().is_empty()).then(|| Left {
                message: Arc::new(Message { role: Role::Assistant, content: text_content(text) }),
                stop: Some(StopReason::Interrupted),
                completed: None,
            });
            self.record_interrupts(cut_off.into_iter().collect()).await?;
        }
        result
    }

    /// `measured`: the request that produced `outcome` held the whole history.
    async fn append_reply(
        &mut self,
        outcome: &Outcome,
        measured: bool,
        completed: ModelCallCompleted,
    ) -> Result<()> {
        let reply = LastReply {
            outcome: outcome.clone(),
            measures_context: measured && outcome.usage.total() > 0,
        };
        self.append(outcome.message.clone(), Some((reply, completed))).await?;
        self.publish_snapshot();
        Ok(())
    }

    /// One model call through the model chain, as [`call`](Self::call) makes, whose reply is
    /// returned but not appended: the history and the turn counter are unchanged. Middleware runs
    /// as for any call, so limits still apply and usage is still counted, and the call's
    /// [`ModelCallCompleted`], journaled before this returns, reports it. A failed write is an
    /// [`Error::Journal`]. For drawing candidate replies, concurrently if wanted, or for a reply
    /// that is not part of the history, such as a summary.
    ///
    /// Unlike `call`, it does not require every tool use in `request` to be answered: the
    /// request need not be the history.
    pub async fn sample(&self, request: ModelRequest) -> Result<Outcome> {
        self.check_consistent()?;
        let (cx, call) = self.cx.for_call();
        self.started(call, None);
        let result = match self.run_model_chain(request, cx).await {
            Ok(outcome) => {
                let completed = Arc::new(Event::from(self.completed(call, None, &outcome)));
                let recorded = self.cx.inner.writer.record(&self.cx.inner.rt, vec![completed]);
                recorded.await.map(|()| outcome)
            }
            Err(e) => Err(e),
        };
        self.ended(call, None, &result);
        result
    }

    fn started(&self, call: u64, turn: Option<u32>) {
        self.cx.telemetry(ModelCallStarted { agent: self.cx.agent_id(), call, turn });
    }

    fn completed(&self, call: u64, turn: Option<u32>, outcome: &Outcome) -> ModelCallCompleted {
        let (stop, usage) = (outcome.stop.clone(), outcome.usage);
        ModelCallCompleted { agent: self.cx.agent_id(), call, turn, stop, usage }
    }

    /// Count a call whose [`ModelCallCompleted`] was journaled, or report one that failed.
    fn ended(&self, call: u64, turn: Option<u32>, result: &Result<Outcome>) {
        match result {
            Ok(outcome) => self.cx.inner.usage.add(outcome.usage),
            Err(e) => self.cx.telemetry(ModelCallFailed {
                agent: self.cx.agent_id(),
                call,
                turn,
                error: e.to_string(),
            }),
        }
    }

    /// Runs the model chain with `cx`, failing as [`until_stopped`](Self::until_stopped) does.
    /// Sub-agents the middleware spawned are cancelled and waited for before it returns.
    ///
    /// The returned outcome carries the tools `request` lets the model call, whatever the
    /// middleware set.
    async fn run_model_chain(&self, request: ModelRequest, cx: Cx) -> Result<Outcome> {
        let offered = offered(&request);
        let work = self.cx.inner.interrupts.current();
        let call = work.token.child_token();
        let (cx, scope) = cx.stopped_by(call.clone()).scoped();
        let req = ModelCallReq { request, provider: self.provider.clone(), cx };
        let outcome = self.until_stopped(&work, &call, self.model_chain.clone().run(req)).await;
        scope.close().await;
        self.report(&work, &outcome);
        outcome.map(|outcome| Outcome { offered: Some(offered), ..outcome })
    }

    /// Runs `run`, the call that `call`, a child of `work`'s token, stops, then cancels `call`.
    /// Fails with [`Error::Cancelled`] as soon as the agent is cancelled and with
    /// [`Error::Interrupted`] as soon as `work` is interrupted, whatever `run` is waiting on. An
    /// `Interrupted` or `Cancelled` from `run` while the agent is not cancelled and `work` not
    /// interrupted, as from a sub-agent it joined or a middleware that cancelled its own token,
    /// fails it with [`Error::Failed`].
    async fn until_stopped<T>(
        &self,
        work: &Work,
        call: &CancellationToken,
        run: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let agent = &self.cx.inner.scope.token;
        let result = tokio::select! {
            biased;
            _ = agent.cancelled() => Err(Error::Cancelled),
            _ = work.token.cancelled() => Err(Error::Interrupted),
            result = run => result,
        };
        call.cancel();
        let interrupted = work.token.is_cancelled() && !agent.is_cancelled();
        match result {
            // `run` saw the interrupt through its `Cx` before this did.
            Err(Error::Cancelled) if interrupted => Err(Error::Interrupted),
            Err(Error::Cancelled) if !work.token.is_cancelled() => Err(Error::Failed(
                "the call was cancelled, but not by a cancel or an interrupt of its agent".into(),
            )),
            Err(Error::Interrupted) if !work.token.is_cancelled() => {
                Err(Error::Failed("the call failed with another agent's interrupt".into()))
            }
            other => other,
        }
    }

    /// Start the agent's next unit of work if `work` was interrupted and `result` reports it,
    /// reporting the interrupt.
    fn report<T>(&self, work: &Work, result: &Result<T>) {
        if matches!(result, Err(Error::Interrupted)) && work.token.is_cancelled() {
            self.cx.inner.interrupts.end(work);
        }
    }

    /// The tools the latest assistant message's tool uses may run: those its request let the
    /// model call when it is a reply, and every tool of the agent's otherwise, as for a message
    /// the policy pushed.
    fn dispatchable(&self) -> Arc<ToolSet> {
        let last = self.history.iter().rfind(|m| m.role == Role::Assistant);
        let offered = self
            .last_reply
            .as_ref()
            .filter(|reply| last.is_some_and(|last| Arc::ptr_eq(&reply.outcome.message, last)))
            .and_then(|reply| reply.outcome.offered.as_deref());
        match offered {
            Some(names) => Arc::new(self.tools.only(names)),
            None => self.tools.clone(),
        }
    }

    /// Answer the [unanswered tool uses](Self::unanswered_tool_uses): run them concurrently
    /// through the tool chain, at most `max_concurrency` at a time, and
    /// append each call's result as its own tool message as soon as the call finishes, failed
    /// calls included. Sub-agents a call spawned are cancelled when it returns, and its result
    /// waits until they have finished. Does nothing when every tool use is answered.
    ///
    /// Each call is looked up among the tools the reply's request let the model call (see
    /// [`call`](Self::call)), so a tool use naming any other answers `unknown tool`, as for a
    /// tool the agent does not have. Tool middleware still sees that call and can run it by
    /// replacing [`ToolCallReq::tools`]. A tool that calls other tools, such as a code tool, calls
    /// them from its own set: a request listing it but not them does not keep them from running.
    ///
    /// If the agent is cancelled or interrupted meanwhile, or before this is called,
    /// in-flight calls are stopped, calls that had already finished keep their results, and each
    /// call without a result gets an error result reading `cancelled`, or `unknown outcome` when
    /// the runtime is shutting down; then this returns [`Error::Cancelled`], or
    /// [`Error::Interrupted`] for an interrupt. If appending a result fails, the calls still
    /// running are stopped and this returns the [`Error::Journal`]; resuming the agent answers
    /// the calls its journal left unanswered with what their tools recover
    /// ([`Tool::recover`](crate::Tool::recover)) or `unknown outcome`. Either way, the sub-agents
    /// of every call have finished when this returns. Dropping this future aborts the calls,
    /// but then their sub-agents are only cancelled; the agent waits for them when it finishes.
    pub async fn dispatch(&mut self, max_concurrency: NonZeroUsize) -> Result<()> {
        self.check_consistent()?;
        self.record_interrupts(Vec::new()).await?;
        let calls = self.unanswered_tool_uses();
        if calls.is_empty() {
            return Ok(());
        }
        let tools = self.dispatchable();
        let work = self.cx.inner.interrupts.current();
        // Stops the tool chains when the agent is cancelled or interrupted, or when a result
        // cannot be appended. A stopped task still closes its call's scope, and a call that
        // finished keeps its result while its sub-agents close.
        let stop = work.token.child_token();
        let concurrency = max_concurrency.get();
        let mut join_set: JoinSet<Result<ToolValue, ToolError>> = JoinSet::new();
        let mut call_of_task: HashMap<tokio::task::Id, usize> = HashMap::new();
        let mut answered = vec![false; calls.len()];
        let mut next_call = 0;

        let mut failure = loop {
            if stop.is_cancelled() {
                break None;
            }
            while next_call < calls.len() && join_set.len() < concurrency {
                let call = &calls[next_call];
                self.cx.telemetry(ToolCallStarted {
                    agent: self.cx.agent_id(),
                    tool_use: call.id.clone(),
                    name: call.name.clone(),
                    input: call.input.clone(),
                    origin: ToolCallOrigin::Model,
                });
                let chain = self.cx.inner.tool_chain.clone();
                let call_stop = stop.child_token();
                let cx = self.cx.for_tool_use(&call.id).stopped_by(call_stop.clone());
                let (cx, scope) = cx.scoped();
                let req = ToolCallReq {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: call.input.clone(),
                    tools: tools.clone(),
                    cx,
                };
                let task = join_set.spawn(AGENT_TASK.scope(self.cx.agent_id(), async move {
                    let result = tokio::select! {
                        biased;
                        _ = call_stop.cancelled() => Err(Error::Cancelled.into()),
                        result = run_tool_chain(chain, req) => result,
                    };
                    call_stop.cancel();
                    scope.close().await;
                    result
                }));
                call_of_task.insert(task.id(), next_call);
                next_call += 1;
            }
            let joined = tokio::select! {
                biased;
                _ = stop.cancelled() => break None,
                joined = join_set.join_next_with_id() => joined,
            };
            let Some(joined) = joined else { return Ok(()) };
            let recorded = self.record_result(&calls, &call_of_task, &mut answered, joined, &stop);
            if let Err(e) = recorded.await {
                break Some(e);
            }
        };

        // Stop what is still running and wait for it, so no tool outlives this call.
        stop.cancel();
        while let Some(joined) = join_set.join_next_with_id().await {
            if failure.is_none()
                && let Err(e) =
                    self.record_result(&calls, &call_of_task, &mut answered, joined, &stop).await
            {
                failure = Some(e);
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        let unanswered = calls.iter().zip(answered).filter(|(_, answered)| !answered);
        let unanswered: Vec<&ToolUse> = unanswered.map(|(call, _)| call).collect();
        if work.token.is_cancelled() && !self.cx.inner.scope.is_cancelled() {
            self.cx.inner.interrupts.end(&work);
            let cancelled =
                |call: &&ToolUse| self.tool_result(call, text_content("cancelled"), true);
            let left = unanswered.iter().map(cancelled).collect();
            self.record_interrupts(left).await?;
            return Err(Error::Interrupted);
        }
        // A shutdown is not a decision about this call; a resumed agent reads `UNKNOWN_OUTCOME`, as
        // for calls its journal left unanswered.
        let stopped = match self.cx.cancel_cause() {
            Some(CancelCause::ShutDown) => UNKNOWN_OUTCOME,
            _ => "cancelled",
        };
        for call in unanswered {
            let content: Content = vec![Box::new(Text { text: stopped.into() })];
            self.append_tool_result(call, content, true).await?;
        }
        Err(Error::Cancelled)
    }

    /// Append the result of a finished tool task, which `stop` stops. A task that failed to join
    /// yields an error result for its call.
    async fn record_result(
        &mut self,
        calls: &[ToolUse],
        call_of_task: &HashMap<tokio::task::Id, usize>,
        answered: &mut [bool],
        joined: std::result::Result<(tokio::task::Id, Result<ToolValue, ToolError>), JoinError>,
        stop: &CancellationToken,
    ) -> Result<()> {
        let (task, result) = match joined {
            Ok((task, result)) => (task, result),
            Err(e) => (e.id(), Err(ToolError::message(format!("tool task failed: {e}")))),
        };
        let index = call_of_task[&task];
        let (content, is_error) = match result {
            // A tool that stopped because its call was stopped gets the result the stop writes.
            Err(ToolError::Cancelled(_)) if stop.is_cancelled() => {
                return Ok(());
            }
            Ok(value) => (value.into_content(), false),
            Err(ToolError::Failed(value)) => (value.into_content(), true),
            Err(error @ ToolError::Cancelled(_)) => (text_content(error.to_string()), true),
        };
        self.append_tool_result(&calls[index], content, is_error).await?;
        answered[index] = true;
        Ok(())
    }

    /// Append `content` as the result of `call`, then report the call completed.
    async fn append_tool_result(
        &mut self,
        call: &ToolUse,
        content: Content,
        is_error: bool,
    ) -> Result<()> {
        let Left { message, completed, .. } = self.tool_result(call, content, is_error);
        self.push(message).await?;
        self.cx.telemetry(completed.expect("a tool result completes its call"));
        Ok(())
    }

    /// A tool message holding `content` as the result of `call`.
    fn tool_result(&self, call: &ToolUse, content: Content, is_error: bool) -> Left {
        let completed = ToolCallCompleted {
            agent: self.cx.agent_id(),
            tool_use: call.id.clone(),
            name: call.name.clone(),
            content: clone_content(&content),
            is_error,
            origin: ToolCallOrigin::Model,
        };
        let result = ToolResult { id: call.id.clone(), content, is_error };
        let message = Arc::new(Message::tool_results(vec![result]));
        Left { message, stop: None, completed: Some(completed) }
    }

    /// The next delivery to this agent's inbox, waiting for one. Fails with [`Error::Closed`]
    /// once the inbox is closed and drained, and with [`Error::Cancelled`] if the agent is
    /// cancelled first.
    ///
    /// It is a wait for input: while the inbox is open, an
    /// [`interrupt`](crate::AgentHandle::interrupt) during it does nothing, and an interrupt
    /// before it that no session call reported is dropped, so neither reaches the work after it.
    /// While the inbox is closed, either fails this with [`Error::Interrupted`] without taking a
    /// delivery. It journals nothing, so it is cancel-safe: the interrupt it reports is journaled
    /// by the next session call that appends, or when the agent finishes.
    pub async fn recv(&mut self) -> Result<Delivery> {
        self.cx.wait_for_input(self.inbox.recv()).await
    }

    /// The next queued delivery, or `None` if nothing is queued. Fails with [`Error::Closed`]
    /// once the inbox is closed and drained. Unlike [`recv`](Self::recv), it does not start a new
    /// unit of interruptible work.
    pub fn try_recv(&mut self) -> Result<Option<Delivery>> {
        self.inbox.try_recv()
    }

    /// Whether the agent's inbox is closed: it takes no more deliveries, though those queued
    /// before the close are still received.
    pub fn is_inbox_closed(&self) -> bool {
        self.inbox.is_closed()
    }

    /// Drop `delivery` without handling it, and say so. Subscribers see a [`DeliveryDropped`],
    /// reason [`Withdrawn`](DropReason::Withdrawn) for a request whose sender has stopped waiting
    /// and [`Discarded`](DropReason::Discarded) otherwise. A request whose sender still waits is
    /// answered with [`Error::Discarded`], so its `request` fails at once with
    /// [`Error::ErrorReply`] holding it rather than waiting out its timeout.
    pub fn discard(&self, delivery: Delivery) {
        let withdrawn = delivery.is_request()
            && (delivery.is_withdrawn()
                || crate::mailbox::reply(
                    &self.cx.inner.rt.router,
                    self.cx.agent_id(),
                    &delivery,
                    Err(Error::Discarded),
                )
                .is_err());
        self.cx.telemetry(DeliveryDropped {
            agent: self.cx.agent_id(),
            from: delivery.from(),
            correlation: delivery.correlation(),
            reason: if withdrawn { DropReason::Withdrawn } else { DropReason::Discarded },
        });
    }
}

/// The result of a model call. One a session returns also carries the tools the policy's request
/// let the model call, which bind [`Session::dispatch`]; clones keep
/// them, and an outcome built with [`new`](Self::new) has none, so every tool runs.
#[derive(Clone)]
pub struct Outcome {
    /// The assistant reply, appended to the agent's history. Its tool uses are the ones
    /// [`Session::step`] dispatches.
    pub message: Arc<Message>,
    /// Why the model stopped.
    pub stop: StopReason,
    /// Tokens the call used.
    pub usage: Usage,
    pub(crate) offered: Option<Arc<[String]>>,
}

/// The latest reply appended to an agent's history, as [`Session::last_reply`] reports it.
#[derive(Clone)]
pub struct LastReply {
    /// The reply, why the model stopped, and the usage of the call that produced it. A context
    /// checkpoint may since have rewritten the message.
    pub outcome: Outcome,
    /// Whether `outcome.usage` measures the current history: the request that produced the reply
    /// held every message of the history before it, as the same messages and in order, its usage
    /// is not zero, and no checkpoint or resume has happened since. Its input and output tokens
    /// are then the size of the history through the reply, plus whatever the request added, such
    /// as an injected system prompt, retrieved context, or tool schemas. Output tokens can also
    /// count reasoning the provider does not return in the message, so the count can overstate
    /// the history.
    pub measures_context: bool,
}

impl Outcome {
    /// An outcome of `message`, which stopped for `stop` and used `usage`.
    pub fn new(message: Arc<Message>, stop: StopReason, usage: Usage) -> Self {
        Self { message, stop, usage, offered: None }
    }

    /// The reply's tool uses, in order.
    pub fn tool_uses(&self) -> Vec<&ToolUse> {
        self.message.tool_uses()
    }
}

/// The error result of a tool call a shutdown cut short, or one a resumed agent's journal left
/// unanswered. Either way the call may have run.
pub(crate) const UNKNOWN_OUTCOME: &str =
    "unknown outcome: the process stopped while this call ran; it may or may not have taken effect";

/// The names of the tools `request` lets the model call.
fn offered(request: &ModelRequest) -> Arc<[String]> {
    let listed = request.tools.iter().map(|spec| &spec.name);
    match &request.params.tool_choice {
        ToolChoice::None => Arc::new([]),
        ToolChoice::Named(name) => listed.filter(|listed| *listed == name).cloned().collect(),
        ToolChoice::Auto | ToolChoice::Required => listed.cloned().collect(),
    }
}

/// Whether `request` holds every message of `history`, as the same messages and in order, with
/// anything else around them. An empty history is never held: the request is then all additions.
fn holds_history(request: &ModelRequest, history: &[Arc<Message>]) -> bool {
    if history.is_empty() {
        return false;
    }
    let mut remaining = history.iter().peekable();
    for message in &request.messages {
        if remaining.peek().is_some_and(|h| Arc::ptr_eq(h, message)) {
            remaining.next();
        }
    }
    remaining.peek().is_none()
}
