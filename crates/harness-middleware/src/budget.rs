//! Resource limits shared across agents: [`Budget`].

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::AgentHandle;
use harness_core::Error;
use harness_core::Limit;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;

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
/// [`Error::BudgetExceeded`] for [`Limit::Depth`], [`Limit::LiveAgents`] or [`Limit::Tokens`].
///
/// # After a restart
///
/// Depth and live agents are facts of the running process, but tokens spent before a restart are
/// not in a new `Budget`'s count. A program restarted on a journal passes them to
/// [`max_total_tokens`](Self::max_total_tokens) as already spent, read from the journal with
/// [`harness_core::usage`] before anything runs:
///
/// ```
/// # use std::sync::Arc;
/// # use futures::TryStreamExt;
/// # use harness_core::Journal;
/// # use harness_middleware::Budget;
/// # async fn rebuild(journal: &dyn Journal) -> harness_core::Result<()> {
/// // Tokens every agent in the journal spent, for a budget that covers the whole runtime.
/// let mut records = Vec::new();
/// let mut agents = journal.agents();
/// while let Some(agent) = agents.try_next().await? {
///     records.extend(journal.load(agent).try_collect::<Vec<_>>().await?);
/// }
/// let spent = harness_core::usage(records).tokens.total();
/// let budget = Arc::new(Budget::new().max_depth(3).max_total_tokens(500_000, spent));
/// # Ok(())
/// # }
/// ```
///
/// - Which agents' spend counts is the caller's choice. With a journal that several runtimes share,
///   pass the records of the agents whose [`AgentSpawned`](harness_core::event::AgentSpawned)
///   lineage places them in trees this runtime ran.
/// - A call in flight when the process stopped is counted by neither the journal nor `Budget`.
/// - `Budget` counts what each reply that reaches its layer of the model chain says it used. The
///   journal also counts the attempts that failed, were stopped or were given up, as far as the
///   provider had said what they used
///   ([`ModelAttemptDiscarded`](harness_core::event::ModelAttemptDiscarded)). So a budget rebuilt
///   from it may start with more spent than the one before had counted.
/// - A running `Budget` does not count a reply made elsewhere, of which a policy made an
///   [`Outcome::new`] for [`Session::append_reply`](harness_core::Session::append_reply): no call
///   for it goes through the model chain. The journal does, so a budget rebuilt from it starts with
///   that reply's tokens spent.
/// - The two differ too when a model middleware outside `Budget` changes a reply's
///   [`Outcome::usage`].
#[derive(Debug)]
pub struct Budget {
    max_depth: Option<u32>,
    max_live_agents: Option<usize>,
    max_total_tokens: Option<u64>,
    tokens: AtomicU64,
}

impl Budget {
    /// A budget with no limits set.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            max_depth: None,
            max_live_agents: None,
            max_total_tokens: None,
            tokens: AtomicU64::new(0),
        }
    }

    /// Reject spawning an agent deeper than `max`. A root agent has depth 1, so `max_depth(1)`
    /// allows no sub-agents and `max_depth(2)` allows a root and its direct sub-agents.
    pub fn max_depth(mut self, max: u32) -> Self {
        self.max_depth = Some(max);
        self
    }

    /// Reject a spawn that would make more than `max` agents live in the runtime at once.
    pub fn max_live_agents(mut self, max: usize) -> Self {
        self.max_live_agents = Some(max);
        self
    }

    /// Stop admitting model calls once `max` tokens have been spent, counting `spent` tokens as
    /// already spent: 0 for a fresh budget, or, for a program restarted on a journal, what the
    /// agents that shared this budget spent, as [`harness_core::usage`] reads it.
    pub fn max_total_tokens(mut self, max: u64, spent: u64) -> Self {
        self.max_total_tokens = Some(max);
        self.tokens = AtomicU64::new(spent);
        self
    }

    /// Tokens spent: the `spent` given to [`max_total_tokens`](Self::max_total_tokens), plus what
    /// every model call through this budget has spent, counted whether or not
    /// `max_total_tokens` is set, saturating at `u64::MAX`.
    pub fn tokens_spent(&self) -> u64 {
        self.tokens.load(Ordering::Acquire)
    }
}

#[async_trait]
impl Middleware<Spawn> for Budget {
    async fn handle(&self, req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let depth = req.lineage().depth();
        if let Some(max) = self.max_depth.filter(|&max| depth > max) {
            let (max, spent) = (u64::from(max), u64::from(depth));
            return Err(Error::BudgetExceeded { limit: Limit::Depth, max, spent });
        }
        let live = req.live_agent_count();
        if let Some(max) = self.max_live_agents.filter(|&max| live > max) {
            let (max, spent) = (max as u64, live as u64);
            return Err(Error::BudgetExceeded { limit: Limit::LiveAgents, max, spent });
        }
        next.run(req).await
    }
}

#[async_trait]
impl Middleware<ModelCall> for Budget {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let spent = self.tokens_spent();
        if let Some(max) = self.max_total_tokens.filter(|&max| spent >= max) {
            return Err(Error::BudgetExceeded { limit: Limit::Tokens, max, spent });
        }
        let out = next.run(req).await?;
        let used = out.usage.total();
        self.tokens
            .update(Ordering::AcqRel, Ordering::Acquire, |tokens| tokens.saturating_add(used));
        Ok(out)
    }
}
