//! Messages as the kernel sees them, and its causes and rules as core reports them.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use harness_kernel::CallId;
use harness_kernel::Cause;
use harness_kernel::Rule;

use crate::content::Block;
use crate::content::Message;
use crate::content::Role;
use crate::error::CancelCause;

/// The id of the tool use that `block` is or answers.
fn call_id(block: &Block) -> Option<&str> {
    let tool_use = block.as_tool_use().map(|tool_use| tool_use.id.as_str());
    tool_use.or_else(|| block.as_tool_result().map(|result| result.id.as_str()))
}

/// The numbers one agent's tool-use ids go by in the kernel.
#[derive(Default)]
pub(crate) struct Ids {
    numbers: HashMap<Arc<str>, CallId>,
    names: HashMap<CallId, Arc<str>>,
    /// The number of the next id. None is given twice, so a number forgotten names nothing.
    next: CallId,
    /// How many were numbered since [`keep`](Self::keep) last looked for ids to forget.
    added: usize,
}

impl Ids {
    pub(crate) fn number(&mut self, id: &str) -> CallId {
        if let Some(number) = self.numbers.get(id) {
            return *number;
        }
        let (number, name) = (self.next, Arc::<str>::from(id));
        self.next += 1;
        self.added += 1;
        self.names.insert(number, name.clone());
        self.numbers.insert(name, number);
        number
    }

    /// The id that goes by `number`, unless [`keep`](Self::keep) has forgotten it.
    pub(crate) fn name(&self, number: CallId) -> Option<&str> {
        self.names.get(&number).map(|name| &**name)
    }

    pub(crate) fn added(&self) -> usize {
        self.added
    }

    /// Forget every id but those that `messages` hold.
    pub(crate) fn keep<'a>(&mut self, messages: impl IntoIterator<Item = &'a Arc<Message>>) {
        let ids = messages.into_iter().flat_map(|message| &message.content).filter_map(call_id);
        let kept: HashSet<CallId> = ids.filter_map(|id| self.numbers.get(id)).copied().collect();
        self.names.retain(|number, _| kept.contains(number));
        self.numbers.retain(|_, number| kept.contains(number));
        self.names.shrink_to(2 * kept.len());
        self.numbers.shrink_to(2 * kept.len());
        self.added = 0;
    }

    pub(crate) fn names(&self, numbers: &[CallId]) -> Vec<String> {
        numbers.iter().filter_map(|number| self.name(*number)).map(str::to_string).collect()
    }

    pub(crate) fn shape(&mut self, message: &Message) -> harness_kernel::Message {
        let role = match message.role {
            Role::System => harness_kernel::Role::System,
            Role::User => harness_kernel::Role::User,
            Role::Assistant => harness_kernel::Role::Assistant,
            Role::Tool => harness_kernel::Role::Tool,
        };
        let (mut uses, mut results) = (Vec::new(), Vec::new());
        for block in &message.content {
            if let Some(tool_use) = block.as_tool_use() {
                uses.push(self.number(&tool_use.id));
            } else if let Some(result) = block.as_tool_result() {
                results.push(self.number(&result.id));
            }
        }
        harness_kernel::Message { role, uses, results }
    }

    pub(crate) fn shapes<'a>(
        &mut self,
        messages: impl IntoIterator<Item = &'a Arc<Message>>,
    ) -> Vec<harness_kernel::Message> {
        messages.into_iter().map(|message| self.shape(message)).collect()
    }
}

impl From<Cause> for CancelCause {
    fn from(cause: Cause) -> Self {
        match cause {
            Cause::Cancelled => CancelCause::Cancelled,
            Cause::ParentFinished => CancelCause::ParentFinished,
            Cause::ShutDown => CancelCause::ShutDown,
        }
    }
}

/// How something breaks `rule`.
pub(crate) fn broken(rule: Rule) -> &'static str {
    match rule {
        Rule::Unanswered => "only tool messages may follow while tool uses have no results",
        Rule::MisplacedCall => "a tool use stands outside an assistant message",
        Rule::DuplicateCall => "two tool uses of one message share an id",
        Rule::MisplacedResult => "a tool result stands outside a tool message",
        Rule::OrphanResult => "a tool result answers no tool use that awaits one",
        Rule::EmptyToolMessage => "a tool message has no tool results",
        Rule::NotAssistant => "a model reply is not an assistant message",
        Rule::NotUser => "an interrupt's note is not a user message",
        Rule::TurnOverflow => "turn counter exhausted",
        Rule::CannotPark => "a tool call is parked that awaits no result or is parked already",
        Rule::CannotUnpark => "a tool call is unparked that is not parked",
        Rule::CheckpointOpen => "it ends with tool uses that have no results",
        Rule::CheckpointEmpty => "it is empty, and the history is not",
        Rule::CheckpointTurns => "it holds more assistant messages than the agent has had turns",
        Rule::CheckpointReply => {
            "the history ends in a model reply, and it does not end in an assistant message"
        }
        Rule::CheckpointInterrupted => "it misstates whether the agent was interrupted",
    }
}
