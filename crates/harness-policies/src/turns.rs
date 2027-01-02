use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use harness_core::Error;
use harness_core::Limit;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Role;
use harness_core::Session;
use harness_core::StopReason;

use crate::OnRefused;

/// How a turn loop steps the model. Every reference policy that calls the model takes one.
#[derive(Clone, Debug)]
pub struct Turns {
    /// What a reply cut off at the output token limit does.
    pub on_max_tokens: OnMaxTokens,
    /// The most model calls one pass of the loop makes. A reply that would need one more fails the
    /// pass with [`Error::BudgetExceeded`] for [`Limit::TurnsPerLoop`]. A resumed agent starts a
    /// new pass. `None` sets no cap.
    pub max_turns: Option<NonZeroU32>,
    /// What the loop does when the model refuses a request for what the history holds: it is too
    /// long, or the model cannot read an image or a document in it.
    pub on_refused: OnRefused,
    /// The most tool calls run at a time for one reply.
    pub max_tool_concurrency: NonZeroUsize,
}

/// What a turn loop does with a reply cut off at the output token limit
/// ([`StopReason::MaxTokens`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnMaxTokens {
    /// Fail with [`Error::UnexpectedStop`].
    Fail,
    /// Call the model again, for at most `in_a_row` cut-off replies in a row; the next one fails
    /// as [`Fail`](Self::Fail) does. Unless the reply has tool uses, whose results already follow
    /// it, `prompt` is first appended to the history as a user message.
    Continue {
        /// The most cut-off replies in a row that are continued.
        in_a_row: NonZeroU32,
        /// The user message that asks the model to go on, such as [`CONTINUE_PROMPT`].
        prompt: String,
    },
}

/// A user message that asks the model to go on with a cut-off reply.
pub const CONTINUE_PROMPT: &str =
    "Your reply was cut off at the output token limit. Continue from where it stopped.";

/// Step the session until the model answers, reading each outcome with a [`TurnLoop`] under
/// `turns`, and return the final reply. It goes on from where the history was left, as
/// [`TurnLoop::resume`] does, so a history that ends with a finished reply returns that reply
/// without calling the model. Each request is passed to `shape` before it is sent; only the request
/// changes, not the history. Pass `|_| {}` to send requests as built.
///
/// `shape` may set the request's params as it likes, such as a
/// [`tool_choice`](harness_core::ModelParams::tool_choice) of none to have the model answer without
/// its tools. What it does to the messages and tools it must do alike to every request of the
/// conversation, at the same place, such as a system message after the instructions: a provider
/// that [binds reasoning](harness_core::without_bound_thinking) to what came before it refuses a
/// later request in which that has changed. [`Session::push`] what is new.
pub async fn run_until_end_turn(
    session: &mut Session,
    turns: &Turns,
    mut shape: impl FnMut(&mut ModelRequest),
) -> Result<Arc<Message>> {
    let (mut pass, left) = TurnLoop::resume(turns, session).await?;
    if let Some((reply, Action::Finish)) = left {
        return Ok(reply);
    }
    loop {
        let stepped = match session.build_request().await {
            Ok(mut request) => {
                shape(&mut request);
                session.step(request, turns.max_tool_concurrency).await
            }
            Err(e) => Err(e),
        };
        let Some(outcome) = turns.on_refused.recover(session, stepped).await? else { continue };
        if let Action::Finish = pass.next_action(session, &outcome).await? {
            return Ok(outcome.message);
        }
    }
}

/// One pass of a turn loop under [`Turns`]: reads each step's outcome and says whether the pass
/// goes on.
#[derive(Clone, Copy, Debug)]
pub struct TurnLoop<'a> {
    turns: &'a Turns,
    taken: u32,
    cut_off_in_a_row: u32,
}

impl<'a> TurnLoop<'a> {
    /// A pass that has taken no steps.
    pub fn new(turns: &'a Turns) -> Self {
        Self { turns, taken: 0, cut_off_in_a_row: 0 }
    }

    /// A pass that goes on from the history `session` holds, which an agent may have been stopped
    /// at any point of. It first [dispatches](Session::dispatch) the tool uses left unanswered,
    /// such as calls the agent [kept parked](harness_core::Agent::keep_parked_calls). If the
    /// history then ends with a model reply, that reply is this pass's first step: it is returned
    /// with what [`next_action`](Self::next_action) says of it, and an error of `next_action` is
    /// returned as this one's. `None` means there is no such reply, so the model is to be called.
    ///
    /// Cut-off replies that were already continued with [`OnMaxTokens::Continue`]'s prompt count
    /// toward its bound.
    pub async fn resume(
        turns: &'a Turns,
        session: &mut Session,
    ) -> Result<(Self, Option<(Arc<Message>, Action)>)> {
        session.dispatch(turns.max_tool_concurrency).await?;
        let mut pass = Self::new(turns);
        let last = last_message_reply(session).cloned();
        if let OnMaxTokens::Continue { prompt, .. } = &turns.on_max_tokens {
            pass.cut_off_in_a_row = continued(session, prompt, last.is_some());
        }
        let Some(reply) = last else { return Ok((pass, None)) };
        let action = pass.next_action(session, &reply).await?;
        Ok((pass, Some((reply.message, action))))
    }

    /// Read `outcome`, this pass's latest step; [`Session::step`] has already answered its tool
    /// uses, whatever the stop reason. `EndTurn` and `StopSequence` finish. A reply with tool uses
    /// continues, so the model sees their results, and so does `Pause`. `MaxTokens` does what
    /// [`Turns::on_max_tokens`] says. `Refusal`, `Other`, and a `ToolUse` stop with no tool uses
    /// fail with [`Error::UnexpectedStop`], and `Interrupted` with [`Error::Interrupted`]. A step
    /// that would continue once the pass has made [`Turns::max_turns`] model calls fails with
    /// [`Error::BudgetExceeded`] for [`Limit::TurnsPerLoop`].
    pub async fn next_action(
        &mut self,
        session: &mut Session,
        outcome: &Outcome,
    ) -> Result<Action> {
        self.taken = self.taken.saturating_add(1);
        let used_tools = !outcome.tool_uses().is_empty();
        let prompt = if outcome.stop == StopReason::MaxTokens {
            self.cut_off_in_a_row += 1;
            match &self.turns.on_max_tokens {
                OnMaxTokens::Continue { in_a_row, prompt }
                    if self.cut_off_in_a_row <= in_a_row.get() =>
                {
                    (!used_tools).then_some(prompt)
                }
                _ => return Err(Error::UnexpectedStop(StopReason::MaxTokens)),
            }
        } else {
            self.cut_off_in_a_row = 0;
            if action(&outcome.stop, used_tools)? == Action::Finish {
                return Ok(Action::Finish);
            }
            None
        };
        if let Some(max) = self.turns.max_turns
            && self.taken >= max.get()
        {
            let (max, spent) = (u64::from(max.get()), u64::from(self.taken));
            return Err(Error::BudgetExceeded { limit: Limit::TurnsPerLoop, max, spent });
        }
        if let Some(prompt) = prompt {
            session.push(Message::user(prompt.as_str())).await?;
        }
        Ok(Action::Continue)
    }
}

/// The latest model reply, if it is the last message of the history.
fn last_message_reply(session: &Session) -> Option<&Outcome> {
    let reply = &session.last_reply()?.outcome;
    session.history().last().filter(|last| Arc::ptr_eq(last, &reply.message)).map(|_| reply)
}

/// How many cut-off replies in a row, each followed by `prompt`, the history ends with, apart from
/// a last message that is a reply itself.
fn continued(session: &Session, prompt: &str, ends_in_reply: bool) -> u32 {
    // Without system messages, which a context layer may have put after a prompt.
    let history = session.history().iter().filter(|m| m.role != Role::System);
    let history: Vec<&Arc<Message>> = history.collect();
    let mut rest = &history[..history.len() - usize::from(ends_in_reply)];
    let finished = |message: &&Arc<Message>| {
        session.last_reply().is_some_and(|reply| {
            Arc::ptr_eq(&reply.outcome.message, *message)
                && reply.outcome.stop != StopReason::MaxTokens
        })
    };
    let mut continued = 0;
    while let [before @ .., reply, asked] = rest
        && reply.role == Role::Assistant
        && !finished(reply)
        && asked.role == Role::User
        && asked.text() == prompt
    {
        continued += 1;
        rest = before;
    }
    continued
}

/// What a policy should do after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The model answered.
    Finish,
    /// Call the model again: it used tools, paused, or was cut off.
    Continue,
}

/// How a reply with stop reason `stop` reads, `MaxTokens` aside.
fn action(stop: &StopReason, used_tools: bool) -> Result<Action> {
    match stop {
        StopReason::Interrupted => Err(Error::Interrupted),
        StopReason::MaxTokens
        | StopReason::Refusal
        | StopReason::ContextOverflow
        | StopReason::Other(_) => Err(Error::UnexpectedStop(stop.clone())),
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
    /// The history ends with a model reply that finished: its stop reason is `EndTurn` or
    /// `StopSequence`, and it has no tool uses.
    Answered(Arc<Message>),
    /// The model has more to do: the history ends with anything but a finished or failed reply,
    /// and its latest work was not interrupted.
    Pending {
        /// This spawn added something besides system messages after the
        /// [restored](Session::restored_len) history.
        new_input: bool,
    },
    /// The history ends with a model reply that stopped short: its stop reason is `MaxTokens`,
    /// `Refusal`, `Other`, or a `ToolUse` with no tool uses. [`TurnLoop::resume`] says whether a
    /// pass under some [`Turns`] goes on from it.
    Failed(StopReason),
    /// The history's latest work ended in an interrupt and nothing was added since
    /// ([`Session::is_interrupted`]), or it ends with a reply an interrupt cut off.
    Interrupted,
}

/// Classify the history `session` holds, as a policy does when it starts: whether it has input,
/// and whether the model has already answered it.
pub fn start(session: &Session) -> Start {
    let history = session.history();
    if history.iter().all(|m| m.role == Role::System) {
        return Start::NoInput;
    }
    if session.is_interrupted() {
        return Start::Interrupted;
    }
    if let Some(reply) = last_message_reply(session) {
        if reply.stop == StopReason::Interrupted {
            return Start::Interrupted;
        }
        match action(&reply.stop, !reply.tool_uses().is_empty()) {
            Ok(Action::Finish) => return Start::Answered(reply.message.clone()),
            Ok(Action::Continue) => {}
            Err(_) => return Start::Failed(reply.stop.clone()),
        }
    }
    let new_input = history.iter().skip(session.restored_len()).any(|m| m.role != Role::System);
    Start::Pending { new_input }
}

/// The [`Error::Failed`] for [`Start::NoInput`].
pub(crate) fn needs_prompt(session: &Session, policy: &str) -> Error {
    let why = if session.history().is_empty() {
        "the history is empty"
    } else {
        "the history holds only instructions"
    };
    Error::Failed(format!("{policy} needs a prompt; {why}"))
}
