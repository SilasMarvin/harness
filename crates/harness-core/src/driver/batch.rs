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
use super::ended_without_result;
use crate::after::After;
use crate::content::Message;
use crate::content::Role;
use crate::content::ToolResult;
use crate::content::ToolUse;
use crate::content::text_content;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::AgentInterrupted;
use crate::event::ContextCheckpoint;
use crate::event::Custom;
use crate::event::MessageAppended;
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

/// What a request brings to be written.
pub(crate) enum Body {
    Message(Arc<Message>),
    /// The history a checkpoint puts in place.
    Context(Vec<Arc<Message>>),
    /// A model's reply. `measured`: its request held the whole history.
    Reply {
        outcome: Outcome,
        measured: bool,
    },
    /// A reply that is not appended.
    Sample(Outcome),
    Event(Custom),
}

/// One write.
#[derive(Default)]
pub(super) struct Batch {
    /// What to journal, and the telemetry that goes out with it, in order.
    pub(super) events: Vec<Arc<Event>>,
    /// It holds the agent's `AgentSpawned`.
    pub(super) starts: bool,
}

/// What an event of a write changes in what core keeps of the agent.
pub(super) enum Change {
    Append(Arc<Message>, Option<LastReply>),
    Replace {
        messages: Vec<Arc<Message>>,
        reply: bool,
    },
    /// A model call completed. `call`: its number and turn, if this agent made it.
    Completed {
        call: Option<(u64, Option<u32>)>,
        usage: Usage,
    },
}

impl Inner {
    /// The events of `items`. What they change is left in `changes`.
    pub(super) fn batch(&mut self, items: Vec<Item>, after: &mut After) -> Batch {
        let mut batch = Batch::default();
        let mut items = items.into_iter().peekable();
        while let Some(Item { entry, source }) = items.next() {
            match entry {
                Entry::Spawned { .. } => {
                    batch.starts = true;
                    self.start_written = true;
                    let spawned = self.spawned.take().expect("an agent is spawned once");
                    batch.add(spawned);
                    let recovers = |next: &Item| next.source == Source::Recovered;
                    if !items.peek().is_some_and(recovers) {
                        self.reinstruct(self.state.history().clone(), &mut batch);
                    }
                }
                Entry::Message { message: shape, .. } if source == Source::Recovered => {
                    self.append_recovered(&shape.results, &mut batch);
                    let mut history = self.state.history().clone();
                    let entry = Entry::Message { message: shape, reply: false };
                    if history.apply(&entry).is_ok() {
                        self.reinstruct(history, &mut batch);
                    }
                }
                Entry::Message { message: shape, .. } => {
                    self.append(&shape.results, source, &mut batch);
                }
                Entry::Checkpoint(checkpoint) => {
                    let Source::Given(op) = source else { continue };
                    let Body::Context(messages) = self.given(op) else { continue };
                    self.replace(messages, checkpoint.turns, &checkpoint, &mut batch);
                }
                Entry::Interrupted { note } => {
                    batch.add(AgentInterrupted { agent: self.id, note });
                }
                Entry::Parked(call) => {
                    let tool_use = self.ids.name(call).to_string();
                    batch.add(ToolCallParked { agent: self.id, tool_use });
                }
                Entry::Unparked(call) => {
                    let tool_use = self.ids.name(call).to_string();
                    batch.add(ToolCallUnparked { agent: self.id, tool_use });
                }
                Entry::Record => {
                    let Source::Given(op) = source else { continue };
                    match self.given(op) {
                        Body::Event(event) => batch.add(event),
                        Body::Sample(outcome) => self.completed(op, &outcome, &mut batch),
                        _ => {}
                    }
                }
                Entry::Finished { cause } => {
                    self.finishing = true;
                    batch.add(self.finished(cause, after));
                }
            }
        }
        batch
    }

    /// The next of what request `op` brought.
    fn given(&mut self, op: Ticket) -> Body {
        let given = self.given.get_mut(&op).and_then(|given| given.pop_front());
        given.expect("the kernel has each thing a request brought written once")
    }

    /// Append the message `source` names, which answers `results`.
    fn append(&mut self, results: &[CallId], source: Source, batch: &mut Batch) {
        let agent = self.id;
        match source {
            Source::Given(op) | Source::Interrupt(op) => match self.given(op) {
                Body::Reply { outcome, measured } => {
                    self.append_reply(&outcome, Some(outcome.usage), measured, batch);
                    self.completed(op, &outcome, batch);
                }
                Body::Message(message) => {
                    batch.add(MessageAppended {
                        agent,
                        message: message.clone(),
                        usage: None,
                        stop: None,
                    });
                    self.changes.push(Change::Append(message, None));
                }
                Body::Context(_) | Body::Sample(_) | Body::Event(_) => {}
            },
            Source::Cut(op) => {
                let text = self.cut.remove(&op).unwrap_or_default();
                let message = Arc::new(Message::assistant(text));
                let outcome = Outcome::new(message, StopReason::Interrupted, Usage::default());
                self.append_reply(&outcome, None, false, batch);
            }
            Source::Returned { dispatch, call } => {
                let answer = self.returned.remove(&(dispatch, call));
                let lost = || (text_content("cancelled"), true);
                self.append_result(call, answer.map_or_else(lost, |(answer, _)| answer), batch);
            }
            Source::Cancelled => {
                for call in results {
                    self.append_result(*call, (text_content("cancelled"), true), batch);
                }
            }
            Source::Unknown => {
                for call in results {
                    self.append_result(*call, (text_content(UNKNOWN_OUTCOME), true), batch);
                }
            }
            Source::Recovered | Source::Agent => {}
        }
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
        });
        let measures_context = measured && outcome.usage.total() > 0;
        let reply = LastReply { outcome: outcome.clone(), measures_context };
        self.changes.push(Change::Append(outcome.message.clone(), Some(reply)));
    }

    /// The model call that `op` made, or whose reply it brought, completed with `outcome`.
    fn completed(&mut self, op: Ticket, outcome: &Outcome, batch: &mut Batch) {
        let (stop, usage) = (outcome.stop.clone(), outcome.usage);
        let made = self.model_calls.remove(&op);
        if let Some((call, turn)) = made {
            batch.add(ModelCallCompleted { agent: self.id, call, turn, stop, usage });
        }
        self.changes.push(Change::Completed { call: made, usage });
    }

    /// Append the result of `call`, one the policy dispatched.
    fn append_result(&mut self, call: CallId, (content, is_error): Answer, batch: &mut Batch) {
        let agent = self.id;
        let id = self.ids.name(call).to_string();
        let name = self.tool_use(call).map(|tool_use| tool_use.name.clone()).unwrap_or_default();
        let result = ToolResult { id: id.clone(), content: content.clone(), is_error };
        let message = Arc::new(Message::tool_results(vec![result]));
        let appended = message.clone();
        batch.add(MessageAppended { agent, message: appended, usage: None, stop: None });
        self.changes.push(Change::Append(message, None));
        let origin = ToolCallOrigin::Model;
        batch.add(ToolCallCompleted { agent, tool_use: id, name, content, is_error, origin });
    }

    fn append_recovered(&mut self, calls: &[CallId], batch: &mut Batch) {
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            let answer = self.recovered.remove(call);
            let (content, is_error) =
                answer.unwrap_or_else(|| (text_content(UNKNOWN_OUTCOME), true));
            let id = self.ids.name(*call).to_string();
            results.push(ToolResult { id, content, is_error });
        }
        let message = Arc::new(Message::tool_results(results));
        let appended = message.clone();
        batch.add(MessageAppended { agent: self.id, message: appended, usage: None, stop: None });
        self.changes.push(Change::Append(message, None));
    }

    /// Put the instructions a resume brought at the head of the history, in the resume's own
    /// write. `history` is the restored history once every result recovered is appended. While it
    /// has open calls no checkpoint may replace it, so the session does it later.
    fn reinstruct(&mut self, history: History, batch: &mut Batch) {
        let Some(instructions) = self.instructions.take() else { return };
        if !history.open().is_empty() {
            if let Some(start) = &mut self.start {
                start.session.instructions = Some(instructions);
            }
            return;
        }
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
        let messages = with_instructions(&messages, &instructions);
        self.replace(messages, history.turns(), &checkpoint, batch);
    }

    /// Replace the history with `messages`. `checkpoint` says the rest.
    fn replace(
        &mut self,
        messages: Vec<Arc<Message>>,
        turn: u32,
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
            turn,
            last_stop: reply.map(|reply| reply.outcome.stop.clone()),
            last_usage: reply.map(|reply| reply.outcome.usage),
            interrupted: checkpoint.interrupted,
        });
        self.changes.push(Change::Replace { messages, reply: checkpoint.reply });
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
        // A journal error the policy returns follows from that failure.
        let result = match (&self.failure, result) {
            (Some(failure), result) => {
                let failed = match &result {
                    Err(agent) if !matches!(*agent.error, Error::Journal(_)) => {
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
                Change::Replace { messages, reply } => {
                    replaced = true;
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
                        facts.usage.add(usage);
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
                Body::Context(context) => messages.extend(context),
                Body::Reply { outcome, .. } | Body::Sample(outcome) => {
                    messages.push(&outcome.message);
                }
                Body::Event(_) => {}
            }
        }
        self.ids.keep(messages);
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
        let id = self.ids.name(call);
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
/// its head when it does not start with one.
pub(crate) fn with_instructions(
    history: &[Arc<Message>],
    instructions: &Arc<Message>,
) -> Vec<Arc<Message>> {
    let kept = match history.first() {
        Some(first) if first.role == Role::System => &history[1..],
        _ => history,
    };
    std::iter::once(instructions.clone()).chain(kept.iter().cloned()).collect()
}

/// `result` as the agent reports it, unless its message nests too deep.
pub(super) fn checked_result(result: Result<Arc<Message>>) -> Result<Arc<Message>> {
    result.and_then(|message| crate::depth::checked_message(message, "the policy's result"))
}
