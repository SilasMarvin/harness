use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::OnceLock;

use futures::stream::BoxStream;
use harness_kernel::ContextEnd;
use harness_kernel::Input;
use harness_kernel::Receive;
use harness_kernel::Request;

use crate::ask::reply;
use crate::attempt::Attempt;
use crate::content::Block;
use crate::content::Message;
use crate::content::Role;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::cx::Cx;
use crate::depth::checked_message;
use crate::depth::checked_messages;
use crate::depth::checked_request;
use crate::driver::Asked;
use crate::driver::Body;
use crate::driver::CallScope;
use crate::driver::Driver;
use crate::driver::Live;
use crate::driver::Waiting;
use crate::driver::with_instructions;
use crate::error::Error;
use crate::error::Result;
use crate::event::DeliveryDropped;
use crate::event::DropReason;
use crate::foreign::Shared;
use crate::journal::Record;
use crate::mailbox::Delivery;
use crate::middleware::ContextUpdate;
use crate::middleware::ContextUpdateReq;
use crate::middleware::ModelCall;
use crate::middleware::ModelCallReq;
use crate::middleware::Next;
use crate::provider::ModelParams;
use crate::provider::ModelRequest;
use crate::provider::Provider;
use crate::provider::StopReason;
use crate::provider::ToolChoice;
use crate::provider::Usage;
use crate::tool::ToolSet;
use crate::watched::Stop;

/// An agent's running state, driven by its [`Policy`](crate::Policy): its history, model and tool
/// chains, and inbox.
///
/// The history is always valid provider input: [`call`](Self::call) refuses to run while tool
/// uses are unanswered, [`push`](Self::push) refuses anything but their results then, and no reply,
/// seed or checkpoint that breaks the pairing of tool uses and results is taken.
///
/// Its operations (`push`, `append_reply`, `call`, `sample`, `step`, `dispatch`, `build_request`,
/// `checkpoint_context`) run one at a time, but for samples, which run together. Any of them may be
/// dropped at any point, as under a timeout, and the session goes on: work that is running is
/// stopped, a write that has been asked for takes effect, and the next operation waits until that
/// is settled. Each method says what else dropping it leaves. One that is neither polled nor
/// dropped, as after [`std::mem::forget`], is not over: every operation after it waits, through a
/// cancel or a shutdown too, and so does whoever waits for the agent to finish, until the policy
/// returns. After a failed journal write, which
/// may still have committed, every later operation fails with its [`Error::Journal`] rather than
/// let the history and the journal diverge; resume the agent to continue from its journal.
///
/// An operation the agent's cancel stops fails with [`Error::Cancelled`], and one an interrupt
/// stops with [`Error::Interrupted`] once the interrupt is journaled. If the agent is cancelled
/// while an interrupted operation is still stopping its work, the operation fails with
/// [`Error::Cancelled`] and the interrupt is not journaled.
pub struct Session {
    cx: Cx,
    provider: Shared<dyn Provider>,
    params: ModelParams,
    context_chain: Next<ContextUpdate>,
    model_chain: Next<ModelCall>,
    /// What the session shows of the history.
    view: View,
    /// See [`restored_len`](Self::restored_len).
    pub(crate) restored: usize,
}

/// A copy of an agent's history, as its journal has it.
#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    /// The history, as [`Session::history`] returns it.
    pub history: Vec<Arc<Message>>,
    /// The agent's turn counter, [`Cx::turn`].
    pub turn: u32,
}

impl Session {
    pub(crate) fn new(
        cx: Cx,
        provider: Shared<dyn Provider>,
        params: ModelParams,
        context_chain: Next<ContextUpdate>,
        model_chain: Next<ModelCall>,
    ) -> Self {
        let (view, restored) = (View::default(), 0);
        Self { cx, provider, params, context_chain, model_chain, view, restored }
    }

    fn driver(&self) -> &Arc<Driver> {
        self.cx.driver()
    }

    /// Show the policy the history as the agent has it now.
    pub(crate) fn show(&mut self) {
        self.view = View::of(self.driver().live());
    }

    /// Return `result` from an operation to the policy.
    fn returns<T>(&mut self, result: Result<T>) -> Result<T> {
        self.show();
        result
    }

    /// The history as the session shows it.
    fn shown(&self) -> &Live {
        self.view.latest()
    }

    /// Ask for `request`, which brings `bodies`.
    fn begin(&self, asked: Asked, bodies: Vec<Body>, request: Request) -> Waiting {
        self.driver().ask(asked, bodies, |op, _| Input::Begin { op, request })
    }

    /// This agent's [`Cx`]: its view of the runtime.
    pub fn cx(&self) -> &Cx {
        &self.cx
    }

    /// The agent's history as it was when the last of this session's async methods returned, with a
    /// value or an error. One that was dropped may still append to the agent's history, which shows
    /// here once the next has returned, as does the note of an interrupt that a wait through
    /// [`cx`](Self::cx) reported. Two things do not wait for that append, which then may show only
    /// later: a [`recv`](Self::recv) that takes a delivery or fails with anything but
    /// [`Error::Interrupted`], and an operation refused because what it was given nests too deep.
    /// [`AgentHandle::snapshot`](crate::AgentHandle::snapshot) and [`Cx::turn`] are of the
    /// moment.
    pub fn history(&self) -> &[Arc<Message>] {
        &self.shown().history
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
        self.cx.runtime().journal().load(self.cx.agent_id())
    }

    /// The [`records`](Self::records) from this agent's newest context checkpoint on, that
    /// checkpoint first, as [`Journal::load_resume`](crate::Journal::load_resume) returns them: all
    /// of them if it has none. A journal can read these without what the checkpoint replaced.
    ///
    /// A custom event recorded before the checkpoint is not among them. Besides
    /// [`checkpoint_context`](Self::checkpoint_context), context middleware that changes the
    /// history writes a checkpoint, and so does a resume with changed
    /// [`instructions`](crate::Agent::instructions). So use this for an event that stops mattering
    /// then, or that can be recorded again.
    pub fn records_since_checkpoint(&self) -> BoxStream<'static, Result<Record>> {
        self.cx.runtime().journal().load_resume(self.cx.agent_id())
    }

    /// The agent's tools.
    pub fn tools(&self) -> &Arc<ToolSet> {
        &self.cx.facts().tools
    }

    /// Whether the agent's latest work ended in an interrupt that a session call reported, and
    /// nothing has been appended to the history since. It becomes true when the interrupt is
    /// journaled and false at the next append. A resumed agent reads it from its journal, and a
    /// resume that brings a seed clears it.
    pub fn is_interrupted(&self) -> bool {
        self.shown().interrupted
    }

    /// Append `message` to the history. Returns once the message is journaled; a failed write is an
    /// [`Error::Journal`] and leaves the history unchanged. Dropping the future leaves the message
    /// appended if its write had been asked for, as it has unless an earlier operation was dropped
    /// and is still being settled.
    ///
    /// Fails with [`Error::UnansweredToolUses`] if the history ends with unanswered tool uses and
    /// `message` is not a [`Role::Tool`] message, and with [`Error::Failed`] if it would leave the
    /// history invalid: a tool message holds at least one result, and only results of tool uses
    /// that are unanswered; other messages hold none; only an assistant message holds tool uses,
    /// no two with one id; and nothing nests more than 127 levels deep.
    pub async fn push(&mut self, message: impl Into<Arc<Message>>) -> Result<()> {
        let pushed = self.append(message.into()).await;
        self.returns(pushed)
    }

    async fn append(&self, message: Arc<Message>) -> Result<()> {
        let message = checked_message(message, "the message")?;
        let shape = message.clone();
        let pushed = self.driver().ask(Asked::Push, vec![Body::Message(message)], |op, ids| {
            Input::Begin { op, request: Request::Push(vec![ids.shape(&shape)]) }
        });
        pushed.await.map(drop)
    }

    /// Durably replace the history the model sees with `replacement`, recorded as a
    /// [`ContextCheckpoint`](crate::event::ContextCheckpoint). The journal keeps every original
    /// record, and the turn counter is unchanged. A resume replays from the newest checkpoint.
    ///
    /// Core checks only structure: a non-empty history cannot become empty, a history ending in a
    /// model reply must still end in an assistant message, and `replacement` cannot hold more
    /// assistant messages than the agent has had turns. Which messages to keep is up to the caller.
    /// Fails with [`Error::UnansweredToolUses`] while the current history has unanswered tool uses,
    /// or if `replacement` has, and with [`Error::Failed`] if it breaks another of these rules or
    /// nests more than 127 levels deep; a rejected replacement leaves the session unchanged.
    ///
    /// The checkpoint is journaled before the history changes. Dropping the future leaves it in
    /// place if its write had been asked for, as for [`push`](Self::push).
    ///
    /// It replaces the history that [`history`](Self::history) shows when it is called. Fails with
    /// [`Error::StaleCheckpoint`], journaling nothing, if the agent's has changed since, by an
    /// operation dropped before it or an interrupt that a wait through a [`Cx`] reported: `history`
    /// then shows the change, to make the replacement again.
    ///
    /// Reasoning in `replacement` that follows a changed or missing message has to go; see
    /// [`without_bound_thinking`](crate::without_bound_thinking).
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
        let replaced = self.replace(replacement).await;
        self.returns(replaced)
    }

    async fn replace(&self, replacement: Vec<Arc<Message>>) -> Result<()> {
        let replacement = checked_messages(replacement, "the replacement")?;
        // The view holds the history it shows, so the agent's is another once it has changed.
        self.driver().checkpoint(&self.shown().history, replacement).await
    }

    /// A request for the whole history, with the agent's tools and model params: the only way
    /// to build a request for the history that runs context middleware. It first runs the agent's
    /// context middleware ([`ContextUpdate`]) over the history and, if the result differs,
    /// checkpoints it as [`checkpoint_context`](Self::checkpoint_context) does, so the request
    /// reflects any compaction. With no context layers it changes nothing, except that the first
    /// one to succeed applies the [`instructions`](crate::Agent::instructions) of a resume that
    /// left calls parked.
    ///
    /// Sub-agents the context middleware spawned are cancelled once the chain returns, and this
    /// waits for them. Dropping the future drops the chain and cancels them; a checkpoint already
    /// being written takes effect. A middleware error leaves the history unchanged. Fails with
    /// [`Error::UnansweredToolUses`] while tool uses are unanswered. Stops the middleware and fails
    /// with [`Error::Cancelled`] as soon as the agent is cancelled, and with
    /// [`Error::Interrupted`] as soon as it is interrupted, unless the checkpoint is already being
    /// written.
    pub async fn build_request(&mut self) -> Result<ModelRequest> {
        let updated = self.update_context().await;
        self.returns(updated)?;
        Ok(ModelRequest {
            messages: self.history().to_vec(),
            tools: self.tools().specs().to_vec(),
            params: self.params.clone(),
        })
    }

    /// Run the context middleware, over the history with the instructions that a resume could not
    /// apply, and replace the history with what it returns.
    async fn update_context(&self) -> Result<()> {
        let driver = self.driver().clone();
        let mut waiting = self.begin(Asked::Context, Vec::new(), Request::Context);
        let (scope, stop) = waiting.run().await?;
        let scope = CallScope::new(driver.clone(), scope);
        // An operation dropped before this one may have changed the history until just now.
        let Live { history: before, mut last_reply, instructions, .. } = driver.live();
        let history = match &instructions {
            Some(instructions) => {
                if let Some(reply) = &mut last_reply {
                    reply.measures_context = false;
                }
                with_instructions(&before, instructions)
            }
            None => before.to_vec(),
        };
        let cx = self.cx.for_chain(scope.id(), stop.clone());
        let input = ContextUpdateReq { history, last_reply, cx };
        let ended = until_stopped(&stop, self.context_chain.clone().run(input)).await;
        scope.close().await;
        let ended = ended.and_then(|messages| checked_messages(messages, "the updated context"));
        let op = waiting.op();
        match ended {
            Ok(messages) if messages == *before => {
                let same = |_: &mut _| Input::ContextEnded { op, end: ContextEnd::Same };
                driver.chain_ended(op, None, Ok(Vec::new()), same);
            }
            Ok(messages) => {
                let shapes = messages.clone();
                let bodies = vec![Body::Context { messages, instructed: instructions.is_some() }];
                driver.chain_ended(op, None, Ok(bodies), |ids| {
                    let end = ContextEnd::Replace(ids.shapes(&shapes));
                    Input::ContextEnded { op, end }
                });
            }
            Err(error) => {
                let failed = |_: &mut _| Input::ContextEnded { op, end: ContextEnd::Failed };
                driver.chain_ended(op, None, Err(error), failed);
            }
        }
        waiting.await?;
        if instructions.is_some() {
            driver.instructed();
        }
        Ok(())
    }

    /// Tool uses of the latest assistant message that no later tool result answers.
    pub fn unanswered_tool_uses(&self) -> Vec<ToolUse> {
        unanswered(&self.shown().history).into_iter().cloned().collect()
    }

    /// The tool results in the history that answer `outcome`'s tool uses, in tool-use order,
    /// however they were added: by [`dispatch`](Self::dispatch), including the `cancelled` and
    /// `unknown outcome` results it appends when stopped, or with [`push`](Self::push). A tool use
    /// not answered yet has no entry. Empty when `outcome`'s message is not in the history, as
    /// for a [`sample`](Self::sample).
    pub fn tool_results(&self, outcome: &Outcome) -> Vec<&ToolResult> {
        let history = self.history();
        let Some(at) = history.iter().rposition(|m| Arc::ptr_eq(m, &outcome.message)) else {
            return Vec::new();
        };
        let results: Vec<&ToolResult> = history[at + 1..]
            .iter()
            .take_while(|m| m.role != Role::Assistant)
            .flat_map(|m| &m.content)
            .filter_map(Block::as_tool_result)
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
        self.shown().last_reply.as_ref()
    }

    /// One model call, then [`dispatch`](Self::dispatch) of the reply's tool uses, at most
    /// `max_concurrency` at a time, whatever the stop reason. Dropping the future has the effect of
    /// dropping the one it is in. The agent is at work from the start of the call to the end of the
    /// dispatch: an interrupt between the two fails this, though the policy also waits for a
    /// delivery. After a [`call`](Self::call) such a wait ends the work.
    pub async fn step(
        &mut self,
        request: ModelRequest,
        max_concurrency: NonZeroUsize,
    ) -> Result<Outcome> {
        let stepped = async {
            let outcome = self.call_model(request, Request::Step).await?;
            // Without an await in between, a drop cannot leave the agent at work.
            self.answer_calls(max_concurrency).await?;
            Ok(outcome)
        };
        let stepped = stepped.await;
        self.returns(stepped)
    }

    /// One model call through the model chain. The reply is appended to the history, journaled
    /// with the call's usage and its [`ModelCallCompleted`](crate::event::ModelCallCompleted)
    /// first, before this returns, and that append advances the turn counter. A call that fails or
    /// is cancelled appends nothing and counts no turn. An interrupted call fails with
    /// [`Error::Interrupted`] after appending the text it had streamed as a reply stopped
    /// [`StopReason::Interrupted`], which counts a turn, unless that text is empty or only
    /// whitespace. That reply is built from the text deltas of the latest attempt, unless that
    /// failed, without the model middleware, and is journaled without usage or a
    /// `ModelCallCompleted`.
    ///
    /// The tools `request` lets the model call bind the reply: [`dispatch`](Self::dispatch) runs
    /// only those of its tool uses. They are the tools `request` lists, none under
    /// [`ToolChoice::None`](crate::ToolChoice::None), and only the named one under
    /// [`ToolChoice::Named`](crate::ToolChoice::Named). A model-call middleware that changes the
    /// request's tools does not change them.
    ///
    /// Take the request from [`build_request`](Self::build_request) if an operation that replaces
    /// the history was dropped before this: [`history`](Self::history) may still show what it
    /// replaced, and a reply to that is bound to it; see
    /// [`without_bound_thinking`](crate::without_bound_thinking). Build another, too, if a
    /// [wait for a delivery](crate::Cx::wait_for_delivery) reported an interrupt since the request
    /// was built: the history may hold its note, which the request does not.
    ///
    /// Fails with [`Error::UnansweredToolUses`] before calling the model if the history ends with
    /// tool uses that [`dispatch`](Self::dispatch) has not answered, and with [`Error::Failed`],
    /// appending nothing, for a reply that would leave the history invalid: it is not an assistant
    /// message, two of its tool uses share an id, it holds a tool result, or it nests more than 127
    /// levels deep. A request that nests deeper than that fails it before the model is called.
    ///
    /// Dropping the future stops the call. A reply whose write had been asked for is appended
    /// nevertheless, and as nobody has seen its tool uses, they are answered with `cancelled`
    /// results before the next operation.
    pub async fn call(&mut self, request: ModelRequest) -> Result<Outcome> {
        let called = self.call_model(request, Request::Call).await;
        self.returns(called)
    }

    async fn call_model(&self, request: ModelRequest, call: Request) -> Result<Outcome> {
        let request = checked_request(request)?;
        let waiting = self.begin(Asked::Call, Vec::new(), call);
        self.run_model_chain(waiting, &self.provider, request, true).await
    }

    /// Append `outcome`, a [`sample`](Self::sample) to keep, or the reply of a model call made
    /// elsewhere, as by an agent of another program, to the history as [`call`](Self::call) appends
    /// its own: it counts a turn, it becomes the [`last_reply`](Self::last_reply), and its tool
    /// uses are to be [dispatched](Self::dispatch). The same replies are refused. Its usage is
    /// journaled with it, but no event reports a model call. Fails with [`Error::Interrupted`] or
    /// [`Error::Cancelled`], appending nothing, if the agent was interrupted or cancelled before.
    /// Dropping the future does what dropping a `call` that has its reply does.
    ///
    /// A model call is counted once in [`AgentHandle::usage`](crate::AgentHandle::usage) and in
    /// what [`usage`](crate::usage) reads from a journal:
    ///
    /// - An outcome that a session returned was counted for the agent that made the call. Appending
    ///   it counts nothing, however often, whichever agent appends it, and also if its fields were
    ///   changed since. So does appending a clone, or that of a [`last_reply`](Self::last_reply).
    /// - One made with [`Outcome::new`] is counted for this agent each time it is appended. To edit
    ///   a reply a session returned, set the outcome's [`message`](Outcome::message) rather than
    ///   make another outcome.
    pub async fn append_reply(&mut self, outcome: Outcome) -> Result<()> {
        let appended = self.append_outcome(outcome).await;
        self.returns(appended)
    }

    async fn append_outcome(&self, outcome: Outcome) -> Result<()> {
        let message = checked_message(outcome.message, "the reply")?;
        let outcome = Outcome { message, ..outcome };
        let mut waiting = self.begin(Asked::Call, Vec::new(), Request::Call);
        let (scope, _) = waiting.run().await?;
        drop(CallScope::new(self.driver().clone(), scope));
        let measured = false;
        self.replied(&waiting, String::new(), Ok(outcome), |outcome| Body::Reply {
            outcome,
            measured,
        });
        waiting.await.map(drop)
    }

    /// One model call through the model chain, as [`call`](Self::call) makes, whose reply is
    /// returned but not appended: the history and the turn counter are unchanged. Middleware runs
    /// as for any call, so limits still apply and usage is still counted, and the call's
    /// [`ModelCallCompleted`](crate::event::ModelCallCompleted), journaled before this returns,
    /// reports it. A failed write is an [`Error::Journal`]. For drawing candidate replies,
    /// concurrently if wanted, or for a reply that is not part of the history, such as a summary.
    ///
    /// Unlike `call`, it does not require every tool use in `request` to be answered: the
    /// request need not be the history. It takes only requests and replies that `call` would.
    ///
    /// Several samples run together, and any other operation waits for them. An interrupt stops
    /// them all, and each fails with [`Error::Interrupted`] once the interrupt is journaled, which
    /// answers tool uses the history left unanswered. Dropping the future stops the call; one that
    /// has its reply is still journaled and counted.
    pub async fn sample(&self, request: ModelRequest) -> Result<Outcome> {
        self.sample_from(&self.provider, request).await
    }

    /// [`sample`](Self::sample) from `provider` in place of the agent's own, as for a summary by a
    /// cheaper model. The agent's model middleware runs around the call, finds `provider` in
    /// [`ModelCallReq::provider`] and may replace it. The events of the call name the model it
    /// requested.
    ///
    /// The [`params`](ModelRequest::params) of a request from
    /// [`build_request`](Self::build_request) are the agent's. Set those that `provider` needs.
    pub async fn sample_from(
        &self,
        provider: &Arc<dyn Provider>,
        request: ModelRequest,
    ) -> Result<Outcome> {
        let request = checked_request(request)?;
        let waiting = self.begin(Asked::Sample, Vec::new(), Request::Sample);
        let sampled = self.run_model_chain(waiting, provider, request, false).await;
        self.view.show(self.driver().live());
        sampled
    }

    /// Run the model chain for `waiting`, a call or a sample, and end it with the chain's reply.
    /// The returned outcome carries the tools `request` lets the model call, whatever the
    /// middleware set.
    async fn run_model_chain(
        &self,
        mut waiting: Waiting,
        provider: &Arc<dyn Provider>,
        request: ModelRequest,
        appends: bool,
    ) -> Result<Outcome> {
        let offered = offered(&request);
        let (scope, stop) = waiting.run().await?;
        let scope = CallScope::new(self.driver().clone(), scope);
        let measured = appends && holds_history(&request, &self.driver().live().history);
        let turn = appends.then(|| self.cx.turn() + 1);
        let (cx, call) = self.cx.for_chain(scope.id(), stop.clone()).for_call(turn);
        self.driver().model_call_started(waiting.op(), call.id(), turn);
        let req = ModelCallReq { request, provider: Arc::clone(provider), turn, cx };
        let ended = until_stopped(&stop, self.model_chain.clone().run(req)).await;
        scope.close().await;
        let ended = ended.and_then(|outcome| {
            let message = checked_message(outcome.message, "the reply")?;
            // Whatever the chain brought, this call used it.
            Ok(Outcome { message, offered: Some(offered), counted: false, ..outcome })
        });
        let replied = ended.as_ref().ok().cloned();
        self.replied(&waiting, call.take_streamed(), ended, |outcome| match appends {
            true => Body::Reply { outcome, measured },
            false => Body::Sample(outcome),
        });
        waiting.await?;
        let replied = replied.map(|outcome| Outcome { counted: true, ..outcome });
        replied.ok_or_else(|| Error::Failed("the call completed without a reply".into()))
    }

    /// End the model call of `waiting` with `ended`. `streamed` is the text to keep of it if an
    /// interrupt cut it off.
    fn replied(
        &self,
        waiting: &Waiting,
        streamed: String,
        ended: Result<Outcome>,
        body: impl FnOnce(Outcome) -> Body,
    ) {
        let op = waiting.op();
        let streamed = Some(streamed).filter(|text| !text.trim().is_empty());
        let text = streamed.is_some();
        let message = ended.as_ref().ok().map(|outcome| outcome.message.clone());
        let bodies = ended.map(|outcome| vec![body(outcome)]);
        self.driver().chain_ended(op, streamed, bodies, |ids| {
            let reply = message.map(|message| ids.shape(&message));
            Input::ModelEnded { op, reply, text }
        });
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
    /// replacing [`ToolCallReq::tools`](crate::middleware::ToolCallReq::tools). A tool that calls
    /// other tools, such as a code tool, calls them from its own set: a request listing it but not
    /// them does not keep them from running.
    ///
    /// If the agent is cancelled or interrupted meanwhile, or before this is called,
    /// in-flight calls are stopped, calls that had already finished keep their results, and each
    /// call without a result gets an error result reading `cancelled`, or `unknown outcome` when
    /// the runtime is shutting down; then this returns [`Error::Cancelled`], or
    /// [`Error::Interrupted`] for an interrupt. A shutdown leaves a call that is
    /// [parked](crate::Cx::parked) unanswered if the agent keeps them. If appending a result fails,
    /// the calls still running are stopped and this returns the [`Error::Journal`]; resuming the
    /// agent answers the calls its journal left unanswered with what their tools recover
    /// ([`Tool::recover`](crate::Tool::recover)) or `unknown outcome`. Either way, the sub-agents
    /// of every call have finished when this returns.
    ///
    /// Of all these only a cancel and a shutdown stop a call that must finish
    /// ([`Tool::must_finish`](crate::Tool::must_finish)); the others wait for it, and its result is
    /// appended.
    ///
    /// Dropping the future stops the calls as an interrupt does. The next operation waits until
    /// they and their sub-agents have finished and every call is answered. So does the agent's end
    /// if the policy returns instead. Parked calls are answered too, unless a shutdown begins
    /// before the calls and their sub-agents have finished and what the calls returned is
    /// journaled.
    pub async fn dispatch(&mut self, max_concurrency: NonZeroUsize) -> Result<()> {
        let dispatched = self.answer_calls(max_concurrency).await;
        self.returns(dispatched)
    }

    async fn answer_calls(&self, max_concurrency: NonZeroUsize) -> Result<()> {
        let request = Request::Dispatch { max: max_concurrency.get() };
        self.begin(Asked::Dispatch, Vec::new(), request).await.map(drop)
    }

    /// The next delivery to this agent's inbox, waiting for one. Fails with [`Error::Closed`]
    /// once the inbox is closed and drained, with [`Error::Cancelled`] if the agent is
    /// cancelled first, and with [`Error::Journal`] once a write of the agent has failed.
    ///
    /// It is a wait for input, which ends the agent's current work: while the inbox is open, an
    /// [`interrupt`](crate::AgentHandle::interrupt) during it does nothing, and an interrupt
    /// before it that no session call reported is dropped, so neither reaches the work after it.
    /// While the inbox is closed, an interrupt before it fails this with [`Error::Interrupted`],
    /// once the interrupt is journaled, without taking a delivery. Cancel-safe: dropping the
    /// future leaves every delivery queued.
    ///
    /// A delivery does not wait for what an operation dropped before may still append, so
    /// [`history`](Self::history) may lack that until another of the session's operations returns.
    /// A [`checkpoint_context`](Self::checkpoint_context) made without it fails with
    /// [`Error::StaleCheckpoint`].
    pub async fn recv(&mut self) -> Result<Delivery> {
        let received = self.receive().await;
        self.returns(received)
    }

    async fn receive(&self) -> Result<Delivery> {
        loop {
            let ready = |op, _: &mut _| Input::Receive { op, how: Receive::Ready };
            self.driver().ask(Asked::Receive, Vec::new(), ready).await?;
            // Taken in the poll that finds it ready, so a drop cannot come between.
            if let Some(delivery) = self.driver().take_delivery()? {
                return Ok(delivery);
            }
        }
    }

    /// The next queued delivery, or `None` if nothing is queued. Fails with [`Error::Closed`]
    /// once the inbox is closed and drained. Unlike [`recv`](Self::recv), it does not end the
    /// agent's current work, which then serves this delivery too.
    pub fn try_recv(&mut self) -> Result<Option<Delivery>> {
        self.driver().take_delivery()
    }

    /// Whether the agent's inbox is closed: it takes no more deliveries, though those queued
    /// before the close are still received.
    pub fn is_inbox_closed(&self) -> bool {
        self.driver().is_inbox_closed()
    }

    /// Drop `delivery` without handling it, and say so. Subscribers see a [`DeliveryDropped`],
    /// reason [`Withdrawn`](DropReason::Withdrawn) for a request whose sender has stopped waiting
    /// and [`Discarded`](DropReason::Discarded) otherwise. A request whose sender still waits is
    /// answered with [`Error::Discarded`], so its `request` fails at once with
    /// [`Error::ErrorReply`] holding it rather than waiting out its timeout.
    pub fn discard(&self, delivery: Delivery) {
        let agent = self.cx.agent_id();
        let withdrawn =
            delivery.is_request() && reply(agent, &delivery, Err(Error::Discarded)).is_err();
        self.cx.telemetry(DeliveryDropped {
            agent,
            from: delivery.from(),
            correlation: delivery.correlation(),
            reason: if withdrawn { DropReason::Withdrawn } else { DropReason::Discarded },
        });
    }
}

/// What a session shows, and what it has come to show since through `&self`. Each is lent out for
/// as long as the session is borrowed.
#[derive(Default)]
struct View {
    live: Live,
    next: OnceLock<Box<View>>,
}

impl View {
    fn of(live: Live) -> Self {
        Self { live, next: OnceLock::new() }
    }

    fn latest(&self) -> &Live {
        let mut at = self;
        while let Some(next) = at.next.get() {
            at = next;
        }
        &at.live
    }

    /// Show `now`, unless it or something later is shown.
    fn show(&self, now: Live) {
        let version = now.version;
        let mut now = Some(now);
        let mut at = self;
        while at.live.version < version {
            if let Some(next) = at.next.get() {
                at = next;
                continue;
            }
            // Of writes that change nothing shown, there may be any number while the session is
            // borrowed.
            if now.as_ref().is_none_or(|now| at.live.shows(now)) {
                return;
            }
            at = at.next.get_or_init(|| {
                Box::new(View::of(now.take().expect("it is as late, so it ends the search")))
            });
        }
    }
}

impl Drop for View {
    /// In a loop, since dropping each in the last would take stack in their number.
    fn drop(&mut self) {
        let mut next = self.next.take();
        while let Some(mut view) = next {
            next = view.next.take();
        }
    }
}

/// Runs `chain` until `stop` is cancelled. What stops this agent the kernel reports itself.
async fn until_stopped<T>(stop: &Stop, chain: impl Future<Output = Result<T>>) -> Result<T> {
    let result = tokio::select! {
        biased;
        () = stop.signal().wait() => Err(Error::Cancelled),
        result = chain => result,
    };
    result.map_err(Error::of_chain)
}

/// The result of a model call. One a session returns also carries the tools the policy's request
/// let the model call, which bind [`Session::dispatch`], and that its usage is counted, so that
/// [`Session::append_reply`] does not count it again. Clones keep both. An outcome built with
/// [`new`](Self::new) has neither: every tool runs, and appending it counts its usage.
#[derive(Clone)]
pub struct Outcome {
    /// The assistant reply, appended to the agent's history. Its tool uses are the ones
    /// [`Session::step`] dispatches.
    pub message: Arc<Message>,
    /// Why the model stopped.
    pub stop: StopReason,
    /// Tokens the reply used. A middleware that ran the call more than once leaves out what its
    /// other attempts used, which each attempt's
    /// [`ModelAttemptDiscarded`](crate::event::ModelAttemptDiscarded) counts.
    pub usage: Usage,
    /// The attempt that made it, `None` if it was built.
    pub(crate) attempt: Option<Arc<Attempt>>,
    pub(crate) offered: Option<Arc<[String]>>,
    /// Its usage counts as an agent's already.
    pub(crate) counted: bool,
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
    ///
    /// Never true for a reply that [`Session::append_reply`] appended, even a sample whose request
    /// held every message: other messages may have been appended since it was drawn.
    pub measures_context: bool,
}

impl Outcome {
    /// An outcome of `message`, which stopped for `stop` and used `usage`.
    pub fn new(message: Arc<Message>, stop: StopReason, usage: Usage) -> Self {
        Self { message, stop, usage, attempt: None, offered: None, counted: false }
    }

    /// The reply's tool uses, in order.
    pub fn tool_uses(&self) -> Vec<&ToolUse> {
        self.message.tool_uses()
    }
}

/// Tool uses of the latest assistant message of `history` that no later tool result answers.
pub(crate) fn unanswered(history: &[Arc<Message>]) -> Vec<&ToolUse> {
    let Some(last) = history.iter().rposition(|m| m.role == Role::Assistant) else {
        return Vec::new();
    };
    let mut pending = history[last].tool_uses();
    for result in history[last + 1..].iter().flat_map(|m| &m.content) {
        if let Some(result) = result.as_tool_result() {
            pending.retain(|tool_use| tool_use.id != result.id);
        }
    }
    pending
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_shows_the_latest_change() {
        let view = View::default();
        for version in 1..=3 {
            view.show(Live { version, interrupted: version % 2 == 1, ..Live::default() });
        }
        assert_eq!(view.latest().version, 3);
        view.show(Live { version: 2, ..Live::default() });
        view.show(Live { version: 4, ..view.latest().clone() });
        assert_eq!(view.latest().version, 3, "nothing later, or nothing else to see");
    }

    #[test]
    fn dropping_a_long_view_takes_no_stack() {
        let mut view = View::default();
        for _ in 0..200_000 {
            view = View { live: Live::default(), next: OnceLock::from(Box::new(view)) };
        }
        drop(view);
    }
}
