//! Reference policies for harness-core.
//!
//! - [`Chat`]: request/response. Calls the model, dispatches tool calls, and repeats until the
//!   model ends its turn.
//! - [`Service`]: inbox-driven. Idles until a peer delivers a message, calls the model on it until
//!   it answers, replies if the sender asked for a reply, then waits again.
//! - [`Collaborative`]: inbox-driven worker for multi-agent conversations. Works continuously,
//!   folding delivered messages into history as they arrive.
//! - [`StructuredOutput`]: like `Chat`, but the final reply must be a JSON value of a given type; a
//!   reply that is not is sent back to the model with the reason.
//!
//! Each handles a model reply with [`next_action`]: [`Session::step`] has already answered any
//! tool uses in it, whatever the stop reason. Then `MaxTokens`, `Refusal`, and `Other` fail with
//! [`Error::UnexpectedStop`]; a reply with tool uses continues so the model sees their results;
//! `Pause` calls the model again to resume; `EndTurn` and `StopSequence` end the turn; and a
//! `ToolUse` stop with no tool uses fails. [`Collaborative::exit_on_tool`] can finish on a
//! successful terminal tool before interpreting the stop reason. An interrupt
//! ([`Error::Interrupted`]) fails [`Chat`] and [`StructuredOutput`], and sends [`Service`] and
//! [`Collaborative`] back to waiting for a delivery. Each reads the history it is
//! spawned or resumed with through [`start`] first: instructions alone are not input, a finished
//! answer is not asked again, and, except in [`Service`], a reply that stopped short fails again.
//! Custom policies can reuse [`run_until_end_turn`], [`next_action`], and [`start`].

mod collaborative;
mod service;
mod structured;

use std::sync::Arc;

use async_trait::async_trait;
pub use collaborative::Collaborative;
use harness_core::Content;
use harness_core::Delivery;
use harness_core::Error;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Policy;
use harness_core::Request;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;
use harness_core::clone_content;
pub use service::Service;
pub use structured::StructuredOutput;

/// Calls the model and dispatches tool calls until the model ends its turn.
///
/// A history that already ends with a finished answer, as when a finished agent is resumed with no
/// new input, is returned without calling the model, and one ending in a reply that stopped short
/// fails as that turn did; see [`start`]. A history with no input, empty or holding only
/// instructions, fails with [`Error::Policy`]. An interrupt fails it with
/// [`Error::Interrupted`].
pub struct Chat;

#[async_trait]
impl Policy for Chat {
    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        match start(session) {
            Start::NoInput => Err(needs_prompt(session, "Chat")),
            Start::Answered(answer) => Ok(answer),
            Start::Failed(stop) => Err(Error::UnexpectedStop(stop)),
            Start::Pending { .. } => run_until_end_turn(session, |_| {}).await,
        }
    }
}

/// Step the session until [`next_action`] says the turn is over, and return the final reply. Each
/// request is passed to `shape` before it is sent, as to add a message or narrow its tools; only
/// the request changes, not the history. Pass `|_| {}` to send requests as built.
pub async fn run_until_end_turn(
    session: &mut Session,
    mut shape: impl FnMut(&mut Request),
) -> Result<Arc<Message>> {
    loop {
        let mut request = session.build_request().await?;
        shape(&mut request);
        let outcome = session.step(request).await?;
        if let Action::Finish = next_action(&outcome)? {
            return Ok(outcome.message);
        }
    }
}

/// What a policy should do after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The model ended its turn.
    Finish,
    /// Call the model again: it used tools, or paused.
    Continue,
}

/// How the reference policies read a step's outcome; see the [crate docs](crate). Fails with
/// [`Error::UnexpectedStop`] for `MaxTokens`, `Refusal`, `Other`, and a `ToolUse` stop with no tool
/// uses.
pub fn next_action(outcome: &Outcome) -> Result<Action> {
    action(&outcome.stop, !outcome.tool_uses().is_empty())
}

fn action(stop: &StopReason, used_tools: bool) -> Result<Action> {
    match stop {
        StopReason::MaxTokens | StopReason::Refusal | StopReason::Other(_) => {
            Err(Error::UnexpectedStop(stop.clone()))
        }
        _ if used_tools => Ok(Action::Continue),
        StopReason::Pause => Ok(Action::Continue),
        StopReason::ToolUse => Err(Error::UnexpectedStop(stop.clone())),
        StopReason::EndTurn | StopReason::StopSequence => Ok(Action::Finish),
    }
}

/// What a history asks of the policy given it; see [`start`].
#[derive(Clone, Debug)]
pub enum Start {
    /// The history is empty or holds only system messages.
    NoInput,
    /// The history ends with a model reply that [`next_action`] reads as finished.
    Answered(Arc<Message>),
    /// The model has more to do: the history ends with anything but a finished or failed reply.
    Pending {
        /// This spawn added nothing but system messages after the [restored](Session::restored)
        /// history.
        restored: bool,
    },
    /// The history ends with a model reply whose stop reason [`next_action`] fails with
    /// [`Error::UnexpectedStop`].
    Failed(StopReason),
}

/// Classify the history `session` holds, as a policy does when it starts: whether it has input,
/// and whether the model has already answered it.
pub fn start(session: &Session) -> Start {
    let history = session.history();
    if history.iter().all(|m| m.role == Role::System) {
        return Start::NoInput;
    }
    if let (Some(last), Some(reply)) = (history.last(), session.last_reply())
        && Arc::ptr_eq(last, &reply.outcome.message)
    {
        match action(&reply.outcome.stop, !last.tool_uses().is_empty()) {
            Ok(Action::Finish) => return Start::Answered(last.clone()),
            Ok(Action::Continue) => {}
            Err(_) => return Start::Failed(reply.outcome.stop.clone()),
        }
    }
    let restored = history.iter().skip(session.restored()).all(|m| m.role == Role::System);
    Start::Pending { restored }
}

/// The [`Error::Policy`] for [`Start::NoInput`].
pub(crate) fn needs_prompt(session: &Session, policy: &str) -> Error {
    let why = if session.history().is_empty() {
        "the history is empty"
    } else {
        "the history holds only instructions"
    };
    Error::Policy(format!("{policy} needs a prompt; {why}"))
}

/// Builds the user message a policy appends for a delivery.
#[derive(Default)]
pub(crate) struct DeliveryContent(Option<Box<DeliveryFn>>);

type DeliveryFn = dyn Fn(&Delivery) -> Content + Send + Sync;

impl DeliveryContent {
    pub(crate) fn new(f: impl Fn(&Delivery) -> Content + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    /// A user message holding the hook's content for `delivery`, or by default its content.
    pub(crate) fn message(&self, delivery: &Delivery) -> Message {
        let content = match &self.0 {
            Some(f) => f(delivery),
            None => clone_content(delivery.content()),
        };
        Message::new(Role::User, content)
    }
}

impl std::fmt::Debug for DeliveryContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeliveryContent").field(&self.0.is_some()).finish()
    }
}
