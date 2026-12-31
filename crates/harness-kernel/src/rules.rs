//! The history rules, over message shapes.

use crate::ids::CallId;
use crate::ids::has;
use crate::ids::without;

/// Who a message is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// Instructions.
    System,
    /// Input to the agent.
    User,
    /// The model.
    Assistant,
    /// Results of tool calls.
    Tool,
}

/// The shape of a message: all of it that the rules depend on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Message {
    /// Who it is from.
    pub role: Role,
    /// The tool uses it holds, in order.
    pub uses: Vec<CallId>,
    /// The calls its tool results answer, in order.
    pub results: Vec<CallId>,
}

/// A replacement history, with what the messages alone do not say.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Checkpoint {
    /// The history from here on.
    pub messages: Vec<Message>,
    /// The agent's turns so far, those whose messages were replaced included.
    pub turns: u32,
    /// The last message is a model reply.
    pub reply: bool,
    /// See [`History::is_interrupted`].
    pub interrupted: bool,
}

/// One durable event of an agent, as the rules see it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Entry {
    /// The agent started, or was resumed.
    Spawned {
        /// It continues an earlier run.
        resumed: bool,
    },
    /// A message was appended.
    Message {
        /// The message.
        message: Message,
        /// A model call of the agent produced it, whole or cut off by an interrupt.
        reply: bool,
    },
    /// The history was replaced.
    Checkpoint(Checkpoint),
    /// The agent's work was interrupted.
    Interrupted {
        /// The message before this entry is the interrupt's note. The rules do not check that
        /// there is one.
        note: bool,
    },
    /// The call waits for something outside the agent, and nothing it guards has run.
    Parked(CallId),
    /// What the call guards may run from here on.
    Unparked(CallId),
    /// Anything durable that the history does not depend on, such as a custom event.
    Record,
    /// The agent finished.
    Finished {
        /// What stopped it, if anything did.
        cause: Option<Cause>,
    },
}

/// What stopped an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cause {
    /// It, or an agent or call it belongs to, was cancelled.
    Cancelled,
    /// The agent it belongs to finished.
    ParentFinished,
    /// The runtime shut down.
    ShutDown,
}

/// The rule an [`Entry`] breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rule {
    /// Calls are open, so only a tool message may follow.
    Unanswered,
    /// A tool use outside an assistant message.
    MisplacedCall,
    /// Two tool uses of one message share an id.
    DuplicateCall,
    /// A tool result outside a tool message.
    MisplacedResult,
    /// A tool result that answers no open call.
    OrphanResult,
    /// A tool message without results.
    EmptyToolMessage,
    /// A model reply that is not an assistant message.
    NotAssistant,
    /// An interrupt note that is not a user message.
    NotUser,
    /// The turn counter is exhausted.
    TurnOverflow,
    /// Parking a call that is not open, or is parked.
    CannotPark,
    /// Unparking a call that is not parked.
    CannotUnpark,
    /// A checkpoint that ends with open calls.
    CheckpointOpen,
    /// An empty checkpoint of a history that is not empty.
    CheckpointEmpty,
    /// A checkpoint whose turn count is not the agent's, is below its assistant messages, or is not
    /// zero although it is empty.
    CheckpointTurns,
    /// A checkpoint that does not end in an assistant message although the history ends in a
    /// reply, or that misstates whether it does.
    CheckpointReply,
    /// A checkpoint that misstates whether the history ends in an interrupt.
    CheckpointInterrupted,
}

/// What an agent's history implies: everything the rules need to judge the next [`Entry`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct History {
    open: Vec<CallId>,
    parked: Vec<CallId>,
    turns: u32,
    empty: bool,
    reply: bool,
    interrupted: bool,
}

impl History {
    /// The empty history.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            open: Vec::new(),
            parked: Vec::new(),
            turns: 0,
            empty: true,
            reply: false,
            interrupted: false,
        }
    }

    /// The tool uses no result answers, in order.
    pub fn open(&self) -> &[CallId] {
        &self.open
    }

    /// The open calls that are parked.
    pub fn parked(&self) -> &[CallId] {
        &self.parked
    }

    /// The assistant messages appended over the agent's life.
    pub fn turns(&self) -> u32 {
        self.turns
    }

    /// It holds no messages.
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// Its last message is a model reply.
    pub fn ends_in_reply(&self) -> bool {
        self.reply
    }

    /// The agent was interrupted, and nothing has been appended since.
    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    /// Whether `entry` may come next.
    pub fn check(&self, entry: &Entry) -> Result<(), Rule> {
        match self.after(entry) {
            Ok(_) => Ok(()),
            Err(rule) => Err(rule),
        }
    }

    /// Take `entry` as the next one. If it breaks a rule, nothing changes.
    pub fn apply(&mut self, entry: &Entry) -> Result<(), Rule> {
        *self = self.after(entry)?;
        Ok(())
    }

    fn after(&self, entry: &Entry) -> Result<History, Rule> {
        match entry {
            Entry::Spawned { .. } | Entry::Record | Entry::Finished { .. } => Ok(self.clone()),
            Entry::Message { message, reply } => self.append(message, *reply),
            Entry::Checkpoint(checkpoint) => self.replace(checkpoint),
            Entry::Interrupted { .. } => {
                if !self.open.is_empty() {
                    return Err(Rule::Unanswered);
                }
                let mut next = self.clone();
                next.interrupted = true;
                Ok(next)
            }
            Entry::Parked(call) => {
                if !has(&self.open, *call) || has(&self.parked, *call) {
                    return Err(Rule::CannotPark);
                }
                let mut next = self.clone();
                next.parked.push(*call);
                Ok(next)
            }
            Entry::Unparked(call) => {
                if !has(&self.parked, *call) {
                    return Err(Rule::CannotUnpark);
                }
                let mut next = self.clone();
                next.parked = without(&next.parked, *call);
                Ok(next)
            }
        }
    }

    /// The history with `message` appended.
    pub(crate) fn append(&self, message: &Message, reply: bool) -> Result<History, Rule> {
        if message.role != Role::Assistant {
            if reply {
                return Err(Rule::NotAssistant);
            }
            if !message.uses.is_empty() {
                return Err(Rule::MisplacedCall);
            }
        }
        if message.role == Role::Tool {
            return self.answer(&message.results);
        }
        if !self.open.is_empty() {
            return Err(Rule::Unanswered);
        }
        if !message.results.is_empty() {
            return Err(Rule::MisplacedResult);
        }
        if !distinct(&message.uses) {
            return Err(Rule::DuplicateCall);
        }
        let mut turns = self.turns;
        if message.role == Role::Assistant {
            if turns == u32::MAX {
                return Err(Rule::TurnOverflow);
            }
            turns += 1;
        }
        Ok(History {
            open: message.uses.clone(),
            parked: Vec::new(),
            turns,
            empty: false,
            reply,
            interrupted: false,
        })
    }

    fn answer(&self, results: &[CallId]) -> Result<History, Rule> {
        if results.is_empty() {
            return Err(Rule::EmptyToolMessage);
        }
        let mut open = self.open.clone();
        let mut parked = self.parked.clone();
        for call in results.iter() {
            if !has(&open, *call) {
                return Err(Rule::OrphanResult);
            }
            open = without(&open, *call);
            parked = without(&parked, *call);
        }
        Ok(History {
            open,
            parked,
            turns: self.turns,
            empty: false,
            reply: false,
            interrupted: false,
        })
    }

    fn replace(&self, checkpoint: &Checkpoint) -> Result<History, Rule> {
        if !self.open.is_empty() {
            return Err(Rule::Unanswered);
        }
        if checkpoint.messages.is_empty() && !self.empty {
            return Err(Rule::CheckpointEmpty);
        }
        if checkpoint.turns != self.turns {
            return Err(Rule::CheckpointTurns);
        }
        let agree = checkpoint.reply == self.reply;
        if !agree {
            return Err(Rule::CheckpointReply);
        }
        let agree = checkpoint.interrupted == self.interrupted;
        if !agree {
            return Err(Rule::CheckpointInterrupted);
        }
        History::restore(checkpoint)
    }

    /// The history `checkpoint` alone gives, as when nothing before it is read.
    pub fn restore(checkpoint: &Checkpoint) -> Result<History, Rule> {
        let mut history = History::new();
        for message in checkpoint.messages.iter() {
            history = history.append(message, false)?;
        }
        if !history.open.is_empty() {
            return Err(Rule::CheckpointOpen);
        }
        if history.turns > checkpoint.turns {
            return Err(Rule::CheckpointTurns);
        }
        if checkpoint.messages.is_empty() && checkpoint.turns != 0 {
            return Err(Rule::CheckpointTurns);
        }
        if checkpoint.reply && !ends_in_assistant(&checkpoint.messages) {
            return Err(Rule::CheckpointReply);
        }
        history.turns = checkpoint.turns;
        history.reply = checkpoint.reply;
        history.interrupted = checkpoint.interrupted;
        Ok(history)
    }
}

/// An entry, by its position, and the rule it breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Invalid {
    /// The entry's or message's index in what was given.
    pub at: usize,
    /// The rule.
    pub rule: Rule,
}

/// The history `entries`, one agent's journal, gives: that of its newest checkpoint and what
/// follows it, or of all of it without one.
pub fn replay(entries: &[Entry]) -> Result<History, Invalid> {
    let mut history = History::new();
    let mut at = newest_checkpoint(entries);
    if at < entries.len()
        && let Entry::Checkpoint(checkpoint) = &entries[at]
    {
        match History::restore(checkpoint) {
            Ok(restored) => history = restored,
            Err(rule) => return Err(Invalid { at, rule }),
        }
        at += 1;
    }
    while at < entries.len() {
        if let Err(rule) = history.apply(&entries[at]) {
            return Err(Invalid { at, rule });
        }
        at += 1;
    }
    Ok(history)
}

/// The index of the newest checkpoint, or 0 without one.
fn newest_checkpoint(entries: &[Entry]) -> usize {
    let mut at = entries.len();
    while at > 0 {
        at -= 1;
        if matches!(entries[at], Entry::Checkpoint(_)) {
            return at;
        }
    }
    0
}

fn distinct(calls: &[CallId]) -> bool {
    let mut seen = Vec::new();
    for call in calls.iter() {
        if has(&seen, *call) {
            return false;
        }
        seen.push(*call);
    }
    true
}

fn ends_in_assistant(messages: &[Message]) -> bool {
    !messages.is_empty() && messages[messages.len() - 1].role == Role::Assistant
}
