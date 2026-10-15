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

/// Calls the model and dispatches tool calls until the model ends its turn, under its [`Turns`].
///
/// A history that already ends with a finished answer, as when a finished agent is resumed with no
/// new input, is returned without calling the model, and one ending in a reply that stopped short
/// fails as that turn did; see [`start`]. A history with no input, empty or holding only
/// instructions, fails with [`Error::Policy`]. An interrupt fails it with
/// [`Error::Interrupted`], and so does resuming it with no new input after one.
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
            Start::Answered(answer) => Ok(answer),
            Start::Failed(stop) => Err(Error::UnexpectedStop(stop)),
            Start::Interrupted => Err(Error::Interrupted),
            Start::Pending { .. } => run_until_end_turn(session, &self.turns, |_| {}).await,
        }
    }
}
