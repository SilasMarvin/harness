//! The writes the kernel asks for, as events.

use std::sync::Arc;

use harness_kernel::CallId;
use harness_kernel::Cause;
use harness_kernel::Entry;
use harness_kernel::History;
use harness_kernel::Item;
use harness_kernel::Source;
use harness_kernel::Ticket;

use super::Answer;
use super::Failure;
use super::Inner;
use super::ModelCallRun;
use super::dropped_call;
use super::ended_without_result;
use crate::after::After;
use crate::attempt::Replied;
use crate::content::Message;
use crate::content::Role;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::content::without_bound_thinking;
use crate::error::Error;
use crate::error::ToolErrorKind;
use crate::event::AgentFinished;
use crate::event::AgentInterrupted;
use crate::event::ContextCheckpoint;
use crate::event::Custom;
use crate::event::MessageAppended;
use crate::event::ModelAttemptDiscarded;
use crate::event::ModelCallCompleted;
use crate::event::ToolCallCompleted;
use crate::event::ToolCallOrigin;
use crate::event::ToolCallParked;
use crate::event::ToolCallUnparked;
use crate::provider::StopReason;
use crate::provider::Usage;
use crate::session::LastReply;
use crate::session::Outcome;
use crate::subscription::Event;

/// The error result of a tool call a shutdown cut short, or one a resumed agent's journal left
/// unanswered. Either way the call may have run.
const UNKNOWN_OUTCOME: &str =
    "unknown outcome: the process stopped while this call ran; it may or may not have taken effect";

fn unknown_outcome() -> Answer {
    Answer::error(UNKNOWN_OUTCOME, Some(ToolErrorKind::UnknownOutcome))
}

/// What a request brings to be written.
pub(crate) enum Body {
    Message(Arc<Message>),
    /// The history a checkpoint puts in place. `instructed`: with the [`Live::instructions`].
    Context {
        messages: Vec<Arc<Message>>,
        instructed: bool,
    },
    /// A model's reply. `measured`: its request held the whole history.
    Reply {
        outcome: Outcome,
        measured: bool,
    },
    /// A reply that is not appended.
    Sample(Outcome),
    Event(Custom),
    Attempt(ModelAttemptDiscarded),
}

/// One write.
#[derive(Default)]
pub(super) struct Batch {
    /// What to journal, and the telemetry that goes out with it, in order.
    pub(super) events: Vec<Arc<Event>>,
    /// It holds the agent's `AgentSpawned`.
    pub(super) starts: bool,
}

/// Core does not hold this part of what the kernel has it write. It is a defect of core's: the
/// write counts as failed, since anything put in its place would be read as what happened.
#[derive(Debug)]
pub(super) struct Missing(&'static str);

impl Missing {
    pub(super) fn failure(&self) -> Failure {
        let Self(what) = self;
        Failure::of_core(Error::Journal(format!("core lost {what} before it was written")))
    }
}

/// What an event of a write changes in what core keeps of the agent.
pub(super) enum Change {
    Append(Arc<Message>, Option<LastReply>),
    Replace {
        messages: Vec<Arc<Message>>,
        reply: bool,
        instructed: bool,
    },
    /// A model call completed. `call`: its number and turn, if this agent made it.
    Completed {
        call: Option<(u64, Option<u32>)>,
        usage: Usage,
    },
    /// An attempt of a model call was discarded.
    Discarded {
        usage: Usage,
        partial: bool,
    },
}

impl Inner {
    /// The events of `items`. What they change is left in `changes`, also on a failure.
    pub(super) fn batch(&mut self, items: Vec<Item>, after: &mut After) -> Result<Batch, Missing> {
        let mut batch = Batch::default();
        let mut items = items.into_iter().peekable();
        while let Some(Item { entry, source }) = items.next() {
            match entry {
                Entry::Spawned { .. } => {
                    batch.starts = true;
                    self.start_written = true;
                    let spawned = self.spawned.take().ok_or(Missing("an agent's start"))?;
                    batch.add(spawned);
                    let recovers = |next: &Item| next.source == Source::Recovered;
                    if !items.peek().is_some_and(recovers) {
                        self.reinstruct(self.state.history().clone(), &mut batch);
                    }
                }
                Entry::Message { message: shape, .. } if source == Source::Recovered => {
                    self.append_recovered(&shape.results, &mut batch)?;
                    let mut history = self.state.history().clone();
                    let entry = Entry::Message { message: shape, reply: false };
                    let applied = history.apply(&entry);
                    applied.map_err(|_| Missing("a history the recovered results follow"))?;
                    self.reinstruct(history, &mut batch);
                }
                Entry::Message { message: shape, .. } => {
                    self.append(&shape.results, source, &mut batch)?;
                }
                Entry::Checkpoint(checkpoint) => {
                    let Body::Context { messages, instructed } = self.given(source)? else {
                        return Err(Missing("a checkpoint's messages"));
                    };
                    self.replace(messages, instructed, &checkpoint, &mut batch);
                }
                Entry::Interrupted { note } => {
                    batch.add(AgentInterrupted { agent: self.id, note });
                }
                Entry::Parked(call) => {
                    let tool_use = self.name(call)?;
                    batch.add(ToolCallParked { agent: self.id, tool_use });
                }
                Entry::Unparked(call) => {
                    let tool_use = self.name(call)?;
                    batch.add(ToolCallUnparked { agent: self.id, tool_use });
                }
                Entry::Record => match (self.given(source)?, source) {
                    (Body::Event(event), _) => batch.add(event),
                    (Body::Attempt(attempt), _) => self.discarded(attempt, &mut batch),
                    (Body::Sample(outcome), Source::Given(op))
                        if self.model_calls.contains_key(&op) =>
                    {
                        self.completed(op, &outcome, &mut batch);
                    }
                    _ => return Err(Missing("a recorded event")),
                },
                Entry::Finished { cause } => {
                    self.finishing = true;
                    // Nothing is written after it, so none of them completes.
                    let calls = self.model_calls.values_mut();
                    let mut replied: Vec<_> =
                        calls.flat_map(|run| std::mem::take(&mut run.replied)).collect();
                    replied.sort_by_key(|made| (made.attempt.call, made.attempt.number));
                    for replied in replied {
                        self.discarded(replied.discarded(), &mut batch);
                    }
                    self.fail_model_calls(&dropped_call(), after);
                    batch.add(self.finished(cause, after));
                }
            }
        }
        Ok(batch)
    }

    /// The next of what the request `source` names brought.
    fn given(&mut self, source: Source) -> Result<Body, Missing> {
        let given = match source {
            Source::Given(op) | Source::Interrupt(op) => self.given.get_mut(&op),
            _ => None,
        };
        given.and_then(|given| given.pop_front()).ok_or(Missing("what a request brought"))
    }

    fn name(&self, call: CallId) -> Result<String, Missing> {
        self.ids.name(call).map(str::to_string).ok_or(Missing("the id of a tool use"))
    }

    /// Append the message `source` names, which answers `results`.
    fn append(
        &mut self,
        results: &[CallId],
        source: Source,
        batch: &mut Batch,
    ) -> Result<(), Missing> {
        let agent = self.id;
        match source {
            Source::Given(op) | Source::Interrupt(op) => match self.given(source)? {
                Body::Reply { outcome, measured } => {
                    self.append_reply(&outcome, Some(outcome.usage), measured, batch);
                    if !outcome.counted {
                        self.completed(op, &outcome, batch);
                    }
                }
                Body::Message(message) => {
                    batch.add(MessageAppended {
                        agent,
                        message: message.clone(),
                        usage: None,
                        stop: None,
                        counted: false,
                    });
                    self.changes.push(Change::Append(message, None));
                }
                Body::Context { .. } | Body::Sample(_) | Body::Event(_) | Body::Attempt(_) => {
                    return Err(Missing("a message"));
                }
            },
            Source::Cut(op) => {
                let text = self.cut.remove(&op).ok_or(Missing("a reply cut off"))?;
                let message = Arc::new(Message::assistant(text));
                let outcome = Outcome::new(message, StopReason::Interrupted, Usage::default());
                self.append_reply(&outcome, None, false, batch);
            }
            Source::Returned { dispatch, call } => {
                let returned = self.returned.remove(&(dispatch, call));
                let (answer, _) = returned.ok_or(Missing("a tool call's result"))?;
                self.append_result(call, answer, batch)?;
            }
            Source::Cancelled => {
                for call in results {
                    let answer = Answer::error("cancelled", Some(ToolErrorKind::Cancelled));
                    self.append_result(*call, answer, batch)?;
                }
            }
            Source::Unknown => {
                for call in results {
                    self.append_result(*call, unknown_outcome(), batch)?;
                }
            }
            Source::Recovered | Source::Agent => return Err(Missing("a message")),
        }
        Ok(())
    }

    fn append_reply(
        &mut self,
        outcome: &Outcome,
        usage: Option<Usage>,
        measured: bool,
        batch: &mut Batch,
    ) {
        batch.add(MessageAppended {
            agent: self.id,
            message: outcome.message.clone(),
            usage,
            stop: Some(outcome.stop.clone()),
            counted: outcome.counted,
        });
        let measures_context = measured && outcome.usage.total() > 0;
        let outcome = Outcome { counted: true, ..outcome.clone() };
        let reply = LastReply { outcome, measures_context };
        self.changes.push(Change::Append(reply.outcome.message.clone(), Some(reply)));
    }

    /// The model call that `op` made, or whose reply it brought, completed with `outcome`.
    fn completed(&mut self, op: Ticket, outcome: &Outcome, batch: &mut Batch) {
        let (stop, usage) = (outcome.stop.clone(), outcome.usage);
        let Some(ModelCallRun { call, turn, replied }) = self.model_calls.remove(&op) else {
            self.changes.push(Change::Completed { call: None, usage });
            return;
        };
        let made = |replied: &Replied| {
            outcome.attempt.as_ref().is_some_and(|by| Arc::ptr_eq(by, &replied.attempt))
        };
        let (by, others): (Vec<_>, Vec<_>) = replied.into_iter().partition(made);
        let by = by.first().map(|replied| &replied.attempt);
        batch.add(ModelCallCompleted {
            agent: self.id,
            call,
            turn,
            attempt: by.map(|attempt| attempt.number),
            model: by.map(|attempt| attempt.model.clone()),
            stop,
            usage,
        });
        self.changes.push(Change::Completed { call: Some((call, turn)), usage });
        for other in others {
            self.discarded(other.discarded(), batch);
        }
    }

    fn discarded(&mut self, attempt: ModelAttemptDiscarded, batch: &mut Batch) {
        let ModelAttemptDiscarded { usage, partial, .. } = attempt;
        batch.add(attempt);
        self.changes.push(Change::Discarded { usage, partial });
    }

    /// Append the result of `call`, one the policy dispatched.
    fn append_result(
        &mut self,
        call: CallId,
        Answer { content, is_error, error_kind }: Answer,
        batch: &mut Batch,
    ) -> Result<(), Missing> {
        let agent = self.id;
        let ToolUse { id, name, .. } = self.tool_use(call).ok_or(Missing("a tool use"))?.clone();
        let result = ToolResult {
            id: id.clone(),
            content: content.clone(),
            is_error,
            error_kind: error_kind.clone(),
        };
        let message = Arc::new(Message::tool_results(vec![result]));
        let appended = message.clone();
        batch.add(MessageAppended {
            agent,
            message: appended,
            usage: None,
            stop: None,
            counted: false,
        });
        self.changes.push(Change::Append(message, None));
        let origin = ToolCallOrigin::Model;
        batch.add(ToolCallCompleted {
            agent,
            tool_use: id,
            name,
            content,
            is_error,
            error_kind,
            origin,
        });
        Ok(())
    }

    fn append_recovered(&mut self, calls: &[CallId], batch: &mut Batch) -> Result<(), Missing> {
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            // Without one its tool recovered nothing.
            let answer = self.recovered.remove(call);
            let Answer { content, is_error, error_kind } = answer.unwrap_or_else(unknown_outcome);
            let id = self.name(*call)?;
            results.push(ToolResult { id, content, is_error, error_kind });
        }
        let message = Arc::new(Message::tool_results(results));
        let appended = message.clone();
        batch.add(MessageAppended {
            agent: self.id,
            message: appended,
            usage: None,
            stop: None,
            counted: false,
        });
        self.changes.push(Change::Append(message, None));
        Ok(())
    }

    /// Put the instructions a resume brought at the head of the history, in the resume's own
    /// write. `history` is the restored history once every result recovered is appended. While it
    /// has open calls no checkpoint may replace it, so the session does it later.
    fn reinstruct(&mut self, history: History, batch: &mut Batch) {
        if !history.open().is_empty() {
            return;
        }
        let Some(instructions) = &self.live.instructions else { return };
        let mut messages = (*self.live.history).clone();
        for change in &self.changes {
            if let Change::Append(message, _) = change {
                messages.push(message.clone());
            }
        }
        let checkpoint = harness_kernel::Checkpoint {
            messages: Vec::new(),
            turns: history.turns(),
            reply: history.ends_in_reply(),
            interrupted: history.is_interrupted(),
        };
        let messages = with_instructions(&messages, instructions);
        self.replace(messages, true, &checkpoint, batch);
    }

    /// Replace the history with `messages`. `checkpoint` says the rest, and `instructed` is that of
    /// [`Body::Context`].
    fn replace(
        &mut self,
        messages: Vec<Arc<Message>>,
        instructed: bool,
        checkpoint: &harness_kernel::Checkpoint,
        batch: &mut Batch,
    ) {
        let reply = self.live.last_reply.as_ref().filter(|_| checkpoint.reply);
        let lineage = self.facts.as_ref().expect("the agent has started").lineage.clone();
        batch.add(ContextCheckpoint {
            agent: self.id,
            version: ContextCheckpoint::VERSION,
            lineage,
            messages: messages.clone(),
            turn: checkpoint.turns,
            last_stop: reply.map(|reply| reply.outcome.stop.clone()),
            last_usage: reply.map(|reply| reply.outcome.usage),
            interrupted: checkpoint.interrupted,
        });
        self.changes.push(Change::Replace { messages, reply: checkpoint.reply, instructed });
    }

    /// The agent's result, now final unless this fails to be written, and its event.
    fn finished(&mut self, cause: Option<Cause>, after: &mut After) -> AgentFinished {
        let shut_down = cause == Some(Cause::ShutDown);
        let result = match self.result.take() {
            Some(Err(failure)) if shut_down && matches!(*failure.error, Error::Cancelled) => {
                Err(Failure::of_core(Error::ShutDown))
            }
            Some(result) => result,
            None => Err(self.failure.clone().unwrap_or_else(ended_without_result)),
        };
        // After a failed write the agent's journal is incomplete, so it cannot finish successfully.
        // An error of a write that the policy returns follows from that failure.
        let result = match (&self.failure, result) {
            (Some(failure), result) => {
                let failed = match &result {
                    Err(agent)
                        if !matches!(*agent.error, Error::Journal(_))
                            && !matches!(*failure.error, Error::HeldElsewhere(_)) =>
                    {
                        let both =
                            format!("{} (the agent had failed: {})", failure.text, agent.text);
                        Failure::of_core(Error::Journal(both))
                    }
                    _ => failure.clone(),
                };
                after.release(result);
                Err(failed)
            }
            (None, result) => result,
        };
        let finished = AgentFinished {
            agent: self.id,
            message: result.as_ref().ok().cloned(),
            error: result.as_ref().err().map(|failure| failure.text.clone()),
            error_kind: result.as_ref().err().map(|failure| failure.kind.clone()),
            cancel_cause: cause.map(Into::into),
        };
        self.result = Some(result);
        finished
    }

    /// The write in progress is durable. Returns whether it replaced the history.
    pub(super) fn apply_changes(&mut self) -> bool {
        self.live.version += 1;
        let mut replaced = false;
        for change in std::mem::take(&mut self.changes) {
            match change {
                Change::Append(message, reply) => {
                    Arc::make_mut(&mut self.live.history).push(message);
                    if reply.is_some() {
                        self.live.last_reply = reply;
                    }
                }
                Change::Replace { messages, reply, instructed } => {
                    replaced = true;
                    if instructed {
                        self.live.instructions = None;
                    }
                    self.live.last_reply = self.live.last_reply.take().filter(|_| reply);
                    if let (Some(reply), Some(last)) = (&mut self.live.last_reply, messages.last())
                    {
                        reply.outcome.message = last.clone();
                        reply.measures_context = false;
                    }
                    self.live.history = Arc::new(messages);
                }
                Change::Completed { usage, .. } => {
                    if let Some(facts) = &self.facts {
                        facts.usage.count(|used| used.add_call(usage));
                    }
                }
                Change::Discarded { usage, partial } => {
                    if let Some(facts) = &self.facts {
                        facts.usage.count(|used| used.add_attempt(usage, partial));
                    }
                }
            }
        }
        replaced
    }

    /// Whether so many ids are new since the last [`forget_ids`](Self::forget_ids) that another
    /// costs each of them a constant.
    pub(super) fn has_unused_ids(&self) -> bool {
        self.ids.added() > 64 + self.live.history.len()
    }

    /// Forget the ids that neither the history nor anything in progress uses. Not while a write is
    /// in progress, whose changes are in neither.
    pub(super) fn forget_ids(&mut self) {
        let mut messages: Vec<&Arc<Message>> = self.live.history.iter().collect();
        for body in self.given.values().flatten() {
            match body {
                Body::Message(message) => messages.push(message),
                Body::Context { messages: context, .. } => messages.extend(context),
                Body::Reply { outcome, .. } | Body::Sample(outcome) => {
                    messages.push(&outcome.message);
                }
                Body::Event(_) | Body::Attempt(_) => {}
            }
        }
        self.ids.keep(messages);
    }

    /// Whether `failure` says that this agent belongs to another runtime.
    fn is_held_elsewhere(&self, failure: &Failure) -> bool {
        matches!(*failure.error, Error::HeldElsewhere(agent) if agent == self.id)
    }

    /// The write in progress failed with `error`.
    pub(super) fn lose_changes(&mut self, error: Failure, after: &mut After) {
        // Until the start is journaled, `start` holds the policy.
        self.given_up |= self.start.is_some();
        for change in std::mem::take(&mut self.changes) {
            if let Change::Completed { call: Some((call, turn)), .. } = change {
                self.model_call_failed(call, turn, &error, after);
            }
        }
        if self.finishing {
            let result = self.result.take();
            let lost = match (&result, &*error.error) {
                // Whatever became of the finish, the agent is another runtime's.
                (Some(Err(agent)), _) if self.is_held_elsewhere(agent) => agent.clone(),
                (Some(Err(agent)), Error::Journal(journal)) => {
                    let both = format!("{journal} (the agent had failed: {})", agent.text);
                    Failure::of_core(Error::Journal(both))
                }
                _ => error.clone(),
            };
            after.release(result);
            self.result = Some(Err(lost));
        }
        self.failure.get_or_insert(error);
    }

    /// The tool use `call` answers, which the history holds.
    pub(super) fn tool_use(&self, call: CallId) -> Option<&ToolUse> {
        let id = self.ids.name(call)?;
        let asked = self.live.history.iter().rev().filter(|m| m.role == Role::Assistant);
        asked.flat_map(|m| m.tool_uses()).find(|tool_use| tool_use.id == id)
    }
}

impl Batch {
    fn add(&mut self, event: impl Into<Event>) {
        self.events.push(Arc::new(event.into()));
    }
}

/// `history` with its leading system message replaced by `instructions`, or with `instructions` at
/// its head when it does not start with one. Reasoning bound to the head it had is left out.
pub(crate) fn with_instructions(
    history: &[Arc<Message>],
    instructions: &Arc<Message>,
) -> Vec<Arc<Message>> {
    let kept = match history.first() {
        Some(first) if first.role == Role::System => &history[1..],
        _ => history,
    };
    std::iter::once(instructions.clone()).chain(without_bound_thinking(kept)).collect()
}

/// `result` as the agent reports it, unless its message nests too deep.
pub(super) fn checked_result(result: Result<Arc<Message>, Error>) -> Result<Arc<Message>, Error> {
    result.and_then(|message| crate::depth::checked_message(message, "the policy's result"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cx;
    use crate::Harness;
    use crate::NoopJournal;
    use crate::driver::Asked;
    use crate::driver::start_pump;
    use crate::event::CustomEvent;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Mark;

    impl CustomEvent for Mark {
        const KIND: &'static str = "batch.mark";
    }

    /// The kernel asks for each of these only of what the driver holds.
    #[tokio::test]
    async fn nothing_is_made_up_for_what_is_missing() {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let cx = Cx::for_test(&harness);
        let message = |results: &[CallId]| Entry::Message {
            message: harness_kernel::Message {
                role: harness_kernel::Role::Tool,
                uses: Vec::new(),
                results: results.to_vec(),
            },
            reply: false,
        };
        let checkpoint = harness_kernel::Checkpoint {
            messages: Vec::new(),
            turns: 0,
            reply: false,
            interrupted: false,
        };
        let missing = [
            (message(&[]), Source::Given(9)),
            (message(&[]), Source::Interrupt(9)),
            (message(&[]), Source::Cut(9)),
            (message(&[]), Source::Agent),
            (message(&[9]), Source::Returned { dispatch: 9, call: 9 }),
            (message(&[9]), Source::Cancelled),
            (message(&[9]), Source::Unknown),
            (message(&[9]), Source::Recovered),
            (Entry::Checkpoint(checkpoint), Source::Given(9)),
            (Entry::Record, Source::Given(9)),
            (Entry::Parked(9), Source::Agent),
            (Entry::Unparked(9), Source::Agent),
            (Entry::Spawned { resumed: false }, Source::Agent),
        ];
        let reply = Arc::new(Message::assistant("sampled"));
        let sample = Body::Sample(Outcome::new(reply, StopReason::EndTurn, Usage::default()));
        cx.driver().inner.lock().given.insert(8, [sample].into());
        let missing = missing.into_iter().chain([(Entry::Record, Source::Given(8))]);
        for (entry, source) in missing {
            let item = Item { entry, source };
            let made = cx.driver().with(|inner, after| inner.batch(vec![item.clone()], after));
            assert!(made.is_err(), "{item:?}");
        }
    }

    #[tokio::test]
    async fn a_write_whose_content_is_missing_fails_the_agents_journal() {
        let harness = Harness::builder(Arc::new(NoopJournal)).build();
        let mut events = harness.subscribe(std::num::NonZeroUsize::MAX);
        let cx = Cx::for_test(&harness);
        let record = |op, _: &mut _| harness_kernel::Input::Record { op };
        let written = cx.driver().ask(Asked::Record, Vec::new(), record);
        start_pump(cx.driver());
        let written = written.await;
        assert!(
            matches!(&written, Err(Error::Journal(why)) if why.contains("core lost")),
            "{written:?}"
        );
        assert!(matches!(cx.record(&Mark).await, Err(Error::Journal(_))));
        assert!(events.try_recv().unwrap().is_none(), "nothing was written");
    }
}
