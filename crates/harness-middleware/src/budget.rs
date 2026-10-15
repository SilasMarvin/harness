//! Resource limits: [`Budget`] for limits shared across agents, [`TurnLimit`] for a per-agent cap
//! on model calls.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::AgentHandle;
use harness_core::Error;
use harness_core::Limit;
use harness_core::Message;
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
/// [`harness_core::usage`] before anything runs. A reply journaled before model calls were
/// journaled has its usage only on its `MessageAppended`, so removing the messages a context
/// checkpoint supersedes from such a journal, as `SqliteJournal::remove_superseded` does, lowers
/// what `usage` reads, and a budget rebuilt from it starts below what was spent:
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
/// - Calls billed but still in flight when the process stopped, and failed calls, are not counted,
///   by the journal or by `Budget`.
/// - `Budget` counts what reaches its layer of the model chain and the journal what the agent's
///   session received, so the two differ only when a model middleware outside `Budget` changes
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
    /// [`Session::sample`](harness_core::Session::sample) calls complete no turn, so they are
    /// not capped; bound them with [`Budget::max_total_tokens`].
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
