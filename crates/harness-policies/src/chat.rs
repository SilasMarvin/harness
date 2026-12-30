use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Result;
use harness_core::Session;

use crate::Start;
use crate::Turns;
use crate::needs_prompt;
use crate::run_until_end_turn;
use crate::start;

/// Calls the model and dispatches tool calls until the model answers, under its [`Turns`].
///
/// It goes on from where its history was left, as [`TurnLoop::resume`](crate::TurnLoop::resume)
/// does: tool uses left unanswered are dispatched, a history that ends with a finished answer, as
/// when a finished agent is resumed with no new input, is returned without calling the model, and
/// one ending in a reply that stopped short does what its [`Turns`] say of that reply. A history
/// with no input, empty or holding only instructions, fails with [`Error::Failed`]. An interrupt
/// fails it with [`Error::Interrupted`], and so does resuming it with no new input after one.
#[derive(Clone, Debug)]
pub struct Chat {
    turns: Turns,
}

impl Chat {
    /// A policy that runs [`run_until_end_turn`] under `turns`.
    pub fn new(turns: Turns) -> Self {
        Self { turns }
    }
}

#[async_trait]
impl Policy for Chat {
    fn name(&self) -> Cow<'static, str> {
        "Chat".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        match start(session) {
            Start::NoInput => Err(needs_prompt(session, "Chat")),
            Start::Interrupted => Err(Error::Interrupted),
            Start::Answered(_) | Start::Failed(_) | Start::Pending { .. } => {
                run_until_end_turn(session, &self.turns, |_| {}).await
            }
        }
    }
}
