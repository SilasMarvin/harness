//! A per-agent cap on completed turns: [`TurnLimit`].

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Limit;
use harness_core::Message;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

/// Caps each agent at `max` completed turns over its whole life, resumes included. The count is
/// the calling agent's own turn counter ([`Cx::turn`](harness_core::Cx::turn)), so one instance can
/// be shared: every agent gets its own `max`. A call attempting turn `max + 1` fails with
/// [`Error::BudgetExceeded`] for [`Limit::Turns`] before it runs. Failed calls complete no turn, so
/// they do not count. Assistant messages an agent is spawned with, in its seed, count as completed
/// turns.
pub struct TurnLimit {
    max: u32,
    warning: Option<(u32, Box<Note>)>,
}

type Note = dyn Fn(u32) -> String + Send + Sync;

impl TurnLimit {
    /// Allow each agent at most `max` completed turns.
    /// [`Session::sample`](harness_core::Session::sample) calls complete no turn, so they use up
    /// none of `max`; bound them with
    /// [`Budget::max_total_tokens`](crate::Budget::max_total_tokens). Once an agent has completed
    /// `max` turns, its samples fail as its other calls do.
    pub fn new(max: u32) -> Self {
        Self { max, warning: None }
    }

    /// Warn the model before it runs out: once `n` or fewer turns remain, counting the one being
    /// requested, add `note(left)` to the request as a system message. Only the request carries
    /// it; the history does not. A limit layered on the runtime warns every agent in it, sub-agents
    /// such as [`Summarize`](crate::Summarize)'s summarizer included.
    pub fn warn_within(
        mut self,
        n: u32,
        note: impl Fn(u32) -> String + Send + Sync + 'static,
    ) -> Self {
        self.warning = Some((n, Box::new(note)));
        self
    }
}

impl std::fmt::Debug for TurnLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnLimit")
            .field("max", &self.max)
            .field("warn_within", &self.warning.as_ref().map(|(n, _)| n))
            .finish()
    }
}

#[async_trait]
impl Middleware<ModelCall> for TurnLimit {
    async fn handle(&self, mut req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let spent = req.cx.turn();
        if spent >= self.max {
            let (max, spent) = (u64::from(self.max), u64::from(spent));
            return Err(Error::BudgetExceeded { limit: Limit::Turns, max, spent });
        }
        let left = self.max - spent;
        if let Some((n, note)) = &self.warning
            && left <= *n
        {
            req.request.messages.push(Arc::new(Message::system(note(left))));
        }
        next.run(req).await
    }
}
