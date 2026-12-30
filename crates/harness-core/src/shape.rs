//! Messages as the kernel sees them, and its causes and rules as core reports them.

use std::collections::HashMap;

use harness_kernel::CallId;
use harness_kernel::Cause;
use harness_kernel::Rule;

use crate::content::Message;
use crate::content::Role;
use crate::error::CancelCause;

/// The numbers one agent's tool-use ids go by in the kernel.
#[derive(Default)]
pub(crate) struct Ids {
    numbers: HashMap<String, CallId>,
    names: Vec<String>,
}

impl Ids {
    pub(crate) fn number(&mut self, id: &str) -> CallId {
        if let Some(number) = self.numbers.get(id) {
            return *number;
        }
        let number = self.names.len() as CallId;
        self.names.push(id.to_string());
        self.numbers.insert(id.to_string(), number);
        number
    }

    /// The id that goes by `number`, which [`number`](Self::number) gave.
    pub(crate) fn name(&self, number: CallId) -> &str {
        &self.names[number as usize]
    }

    pub(crate) fn names(&self, numbers: &[CallId]) -> Vec<String> {
        numbers.iter().map(|number| self.name(*number).to_string()).collect()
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
        messages: impl IntoIterator<Item = &'a std::sync::Arc<Message>>,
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
