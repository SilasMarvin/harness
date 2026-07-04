//! Token and turn budget middleware. Three pieces installed side-by-side so
//! the same `Arc<Budget>` instance is shared between the `ModelCall` (in-loop),
//! `Spawn` (boundary), and `ToolCall` (in-loop) chains:
//!
//! ```ignore
//! use middleware::budget::Budget;
//! let budget = Arc::new(Budget::new(limits));
//! harness_core::Agent::new(provider, policy)
//!     .layer_model(budget.clone())
//!     .layer_spawn(budget.clone())
//!     .layer_tool(budget);
//! ```
//!
//! No default installation: opt in like any other middleware.

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use harness_core::config::Limits;
use harness_core::context::Cx;
use harness_core::error::Error;
use harness_core::error::Result;
use harness_core::middleware::BoundaryMiddleware;
use harness_core::middleware::BoundaryNext;
use harness_core::middleware::InLoopMiddleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::Next;
use harness_core::middleware::Outcome;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::middleware::ToolCall;
use harness_core::middleware::ToolInvoke;
use harness_core::runtime::AgentHandle;

pub struct Budget {
    limits: Limits,
    tokens: AtomicU64,
}

impl Budget {
    pub fn new(limits: Limits) -> Self {
        Self { limits, tokens: AtomicU64::new(0) }
    }
}

#[async_trait]
impl BoundaryMiddleware<Spawn> for Budget {
    async fn handle(&self, req: SpawnReq, next: BoundaryNext<Spawn>) -> Result<AgentHandle> {
        if req.depth > self.limits.max_depth {
            return Err(Error::BudgetExceeded("depth".into()));
        }
        if req.live_agents >= self.limits.max_live {
            return Err(Error::BudgetExceeded("live".into()));
        }
        next.run(req).await
    }
}

#[async_trait]
impl InLoopMiddleware<ModelCall> for Budget {
    async fn handle(
        &self,
        req: harness_core::provider::Request,
        cx: Cx,
        next: Next<ModelCall>,
    ) -> Result<Outcome> {
        // `max_turns` is inclusive: the turn that pushed `cx.turn()` to
        // `max_turns` is still allowed. The (max_turns + 1)-th turn is the
        // first one rejected.
        if cx.turn() > self.limits.max_turns {
            return Err(Error::BudgetExceeded("turns".into()));
        }
        let out = next.run(req, cx).await?;
        let added = out.usage.input_tokens + out.usage.output_tokens;
        let prev = self.tokens.load(Ordering::SeqCst);
        let total = prev + added;
        if total > self.limits.max_tokens {
            // Don't commit on failure — a single oversize turn should not
            // permanently lock the agent out of subsequent turns.
            return Err(Error::BudgetExceeded("tokens".into()));
        }
        self.tokens.store(total, Ordering::SeqCst);
        Ok(out)
    }
}

// No-op `InLoopMiddleware<ToolCall>` so callers can `.layer_tool(Arc::new(Budget::new(...)))`
// without a type mismatch.
#[async_trait]
impl InLoopMiddleware<ToolCall> for Budget {
    async fn handle(
        &self,
        req: ToolInvoke,
        cx: Cx,
        next: Next<ToolCall>,
    ) -> Result<harness_core::content::Content> {
        next.run(req, cx).await
    }
}
