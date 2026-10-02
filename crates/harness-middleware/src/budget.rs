//! Resource limits: [`Budget`] for limits shared across agents, [`TurnLimit`] for a per-agent cap
//! on model calls.

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::AgentHandle;
use harness_core::Error;
use harness_core::Limit;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::Spawn;
use harness_core::SpawnReq;

/// One pool of limits shared by every agent whose chains hold the same `Arc<Budget>`. Layer it on
/// the `Spawn` chain for the spawn limits and on the `ModelCall` chain for the token limit;
/// layering it on the [`Harness`](harness_core::Harness) covers every agent in the runtime.
///
/// - Depth and live agents are checked against the facts core reports in [`SpawnReq`], so they
///   limit the whole runtime regardless of which agents share the budget.
/// - Tokens are one counter for every model call through this budget. A call is admitted while the
///   tokens spent are below the limit. Its usage (every input token, cached or not, plus output) is
///   committed when it returns, because the provider has billed it, and the call returns its reply
///   even if that pushes the total over the limit; every later call is then rejected before it
///   runs. Calls already in flight when the limit is reached also complete and are counted, so the
///   total can overshoot by what they spend.
///
/// Each limit is unset (unlimited) until configured. Exceeding one fails with
/// [`Error::BudgetExceeded`] naming it: [`Limit::Depth`], [`Limit::Live`], or [`Limit::Tokens`].
#[derive(Debug, Default)]
pub struct Budget {
    max_depth: Option<usize>,
    max_live: Option<usize>,
    max_tokens: Option<u64>,
    tokens: AtomicU64,
}

impl Budget {
    /// A budget with no limits set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reject spawning an agent deeper than `max`. A root agent has depth 1, so `max_depth(1)`
    /// allows no sub-agents and `max_depth(2)` allows a root and its direct sub-agents.
    pub fn max_depth(mut self, max: usize) -> Self {
        self.max_depth = Some(max);
        self
    }

    /// Reject a spawn that would make more than `max` agents live in the runtime at once.
    pub fn max_live(mut self, max: usize) -> Self {
        self.max_live = Some(max);
        self
    }

    /// Stop admitting model calls once `max` tokens have been spent.
    pub fn max_tokens(mut self, max: u64) -> Self {
        self.max_tokens = Some(max);
        self
    }

    /// Tokens spent so far by every model call through this budget, counted whether or not
    /// [`max_tokens`](Self::max_tokens) is set.
    pub fn tokens_spent(&self) -> u64 {
        self.tokens.load(Ordering::Acquire)
    }
}

#[async_trait]
impl Middleware<Spawn> for Budget {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let exceeded = |limit, max: usize, spent: usize| Error::BudgetExceeded {
            limit,
            max: max as u64,
            spent: spent as u64,
        };
        if let Some(max) = self.max_depth.filter(|&max| req.depth() > max) {
            return Err(exceeded(Limit::Depth, max, req.depth()));
        }
        if let Some(max) = self.max_live.filter(|&max| req.live_agents() > max) {
            return Err(exceeded(Limit::Live, max, req.live_agents()));
        }
        next.run(req).await
    }
}

#[async_trait]
impl Middleware<ModelCall> for Budget {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let spent = self.tokens_spent();
        if let Some(max) = self.max_tokens.filter(|&max| spent >= max) {
            return Err(Error::BudgetExceeded { limit: Limit::Tokens, max, spent });
        }
        let out = next.run(req).await?;
        self.tokens.fetch_add(out.usage.total_input() + out.usage.output_tokens, Ordering::AcqRel);
        Ok(out)
    }
}

/// Caps each agent at `max` completed turns over its whole life, resumes included. The count is
/// the calling agent's own turn counter ([`Cx::turn`](harness_core::Cx::turn)), so one instance can
/// be shared: every agent gets its own `max`. A call attempting turn `max + 1` fails with
/// [`Error::BudgetExceeded`] ([`Limit::Turns`]) before it runs. Failed calls complete no turn, so
/// they do not count. Assistant messages an agent is spawned with, in its seed, count as completed
/// turns.
#[derive(Debug)]
pub struct TurnLimit {
    max: u32,
}

impl TurnLimit {
    /// Allow each agent at most `max` completed turns.
    /// [`Session::sample`](harness_core::Session::sample) calls complete no turn, so they are
    /// not capped; bound them with [`Budget::max_tokens`].
    pub fn new(max: u32) -> Self {
        Self { max }
    }
}

#[async_trait]
impl Middleware<ModelCall> for TurnLimit {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let spent = req.cx.turn();
        if spent >= self.max {
            let (max, spent) = (u64::from(self.max), u64::from(spent));
            return Err(Error::BudgetExceeded { limit: Limit::Turns, max, spent });
        }
        next.run(req).await
    }
}
