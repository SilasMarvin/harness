//! A per-agent cap on completed turns, [`TurnLimit`], and a warning before it is reached,
//! [`TurnWarning`].

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Limit;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Role;
use harness_core::middleware::ContextUpdate;
use harness_core::middleware::ContextUpdateReq;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

/// Caps each agent at `max` completed turns over its whole life, resumes included. The count is
/// the calling agent's own turn counter ([`Cx::turn`](harness_core::Cx::turn)), so one instance can
/// be shared: every agent gets its own `max`. A call attempting turn `max + 1` fails with
/// [`Error::BudgetExceeded`] for [`Limit::Turns`] before it runs. Failed calls complete no turn, so
/// they do not count. Assistant messages an agent is spawned with, in its seed, count as completed
/// turns. A [`Session::sample`](harness_core::Session::sample) attempts no turn, so it is neither
/// counted nor refused; bound samples with
/// [`Budget::max_total_tokens`](crate::Budget::max_total_tokens).
///
/// The model does not see the limit coming; [`TurnWarning`] tells it.
#[derive(Debug, Clone, Copy)]
pub struct TurnLimit {
    max: u32,
}

impl TurnLimit {
    /// Allow each agent at most `max` completed turns.
    pub fn new(max: u32) -> Self {
        Self { max }
    }
}

#[async_trait]
impl Middleware<ModelCall> for TurnLimit {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let spent = req.turn.map_or(0, |turn| turn - 1);
        if req.turn.is_some() && spent >= self.max {
            let (max, spent) = (u64::from(self.max), u64::from(spent));
            return Err(Error::BudgetExceeded { limit: Limit::Turns, max, spent });
        }
        next.run(req).await
    }
}

/// Tells the model that its turns run out: once `within` or fewer of an agent's `max` turns remain,
/// counting the one to come, a system message is appended to its history before each. Layer it with
/// [`layer_context`](harness_core::Agent::layer_context), beside a [`TurnLimit`] of the same `max`;
/// it limits nothing itself. Layered on the runtime it warns every agent, sub-agents included.
///
/// ```
/// # use std::sync::Arc;
/// # use harness_core::Agent;
/// use harness_middleware::TurnLimit;
/// use harness_middleware::TurnWarning;
///
/// # fn limited(agent: Agent) -> Agent {
/// agent.layer_model(Arc::new(TurnLimit::new(16))).layer_context(Arc::new(TurnWarning::new(
///     16,
///     3,
///     |left| format!("{left} turns left."),
/// )))
/// # }
/// ```
///
/// The notes stay in the history. The model's reply to one is written after it, and a provider that
/// [binds reasoning](harness_core::without_bound_thinking) to what came before it refuses a history
/// that has lost it. Each note is a context checkpoint, which journals the whole history again, so
/// keep `within` small. A request built again for the same turn, as after a failed call, adds no
/// second note, provided the note's text depends only on the turns left. There is none for a turn
/// that goes on from a reply with nothing after it, such as one that stopped with
/// [`Pause`](harness_core::StopReason::Pause).
pub struct TurnWarning {
    max: u32,
    within: u32,
    note: Box<Note>,
}

type Note = dyn Fn(u32) -> String + Send + Sync;

impl TurnWarning {
    /// Warn an agent of at most `max` turns when `within` or fewer are left, with `note` of how
    /// many are.
    pub fn new(
        max: u32,
        within: u32,
        note: impl Fn(u32) -> String + Send + Sync + 'static,
    ) -> Self {
        Self { max, within, note: Box::new(note) }
    }
}

impl std::fmt::Debug for TurnWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnWarning")
            .field("max", &self.max)
            .field("within", &self.within)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Middleware<ContextUpdate> for TurnWarning {
    async fn handle(
        &self,
        input: ContextUpdateReq,
        next: Next<ContextUpdate>,
    ) -> Result<Vec<Arc<Message>>> {
        let left = self.max.saturating_sub(input.cx.turn());
        let mut messages = next.run(input).await?;
        if left == 0 || left > self.within {
            return Ok(messages);
        }
        let replied = messages.iter().rposition(|m| m.role == Role::Assistant);
        let since = &messages[replied.map_or(0, |at| at + 1)..];
        let note = Message::system((self.note)(left));
        if !since.is_empty() && since.iter().all(|m| **m != note) {
            messages.push(Arc::new(note));
        }
        Ok(messages)
    }
}
