//! Boundary middleware: runs at the edge of an agent's lifecycle
//! (e.g. [`Spawn`]), where there is no current agent and therefore
//! no meaningful [`Cx`]. The parent context — if any — is captured
//! on the request itself ([`SpawnReq::parent`], [`SpawnReq::runtime`],
//! [`SpawnReq::parent_cancel`]) so the middleware can read what it
//! needs without a fabricated `Cx`.
//!
//! Used for [`Spawn`]. See [`super::in_loop`] for the in-loop
//! counterpart (e.g. [`super::ModelCall`], [`super::ToolCall`])
//! where the `Cx` is the current agent.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;

use super::Operation;
use crate::error::Result;
use crate::runtime::Agent;
use crate::runtime::AgentHandle;

pub struct Spawn;
impl Operation for Spawn {
    type In = SpawnReq;
    type Out = AgentHandle;
}

pub struct SpawnReq {
    pub agent: Agent,
    pub seed: Vec<Arc<crate::content::Message>>,
    pub labels: std::collections::BTreeMap<String, String>,
    /// `None` for a root agent (no parent), `Some(parent_id)` for
    /// a sub-agent. The terminal emits `AgentSpawned { parent, .. }`
    /// with this value directly, so the event log distinguishes
    /// root-spawned agents from sub-agents honestly.
    pub parent: Option<crate::id::AgentId>,
    pub depth: usize,
    pub live_agents: usize,
    /// Cancel token to derive the new agent's cancel from. For a
    /// root spawn this is the runtime's `cancel_root`; for a
    /// sub-agent it's the parent `Cx`'s cancel. The cancel cascade
    /// is preserved at the data level — cancelling a parent
    /// cancels its children.
    pub parent_cancel: tokio_util::sync::CancellationToken,
    /// The runtime this agent will live in. The terminal uses
    /// this directly instead of pulling it from the caller's
    /// `Cx`, so the `Spawn` chain doesn't need a real agent
    /// `Cx` to dispatch.
    pub runtime: std::sync::Arc<crate::runtime::RuntimeShared>,
    /// Optional caller-supplied inbox. When `Some`, the spawned
    /// agent uses this [`crate::Mailbox`] instead of one created by
    /// the terminal. The bundled `Address` becomes the agent's
    /// external address. Lets multi-agent orchestrators share
    /// mailboxes without losing track of which receiver belongs
    /// to which agent.
    pub inbox: Option<crate::Mailbox>,
}

/// Middleware for boundary operations ([`Spawn`]). Runs at the
/// edge of an agent's lifecycle with no `Cx` — the parent context
/// is on the request.
#[async_trait]
pub trait BoundaryMiddleware<Op: Operation>: Send + Sync {
    async fn handle(&self, input: Op::In, next: BoundaryNext<Op>) -> Result<Op::Out>;
}

pub struct BoundaryNext<Op: Operation> {
    chain: Arc<[Arc<dyn BoundaryMiddleware<Op>>]>,
    terminal: Arc<dyn BoundaryTerminal<Op>>,
}

impl<Op: Operation> BoundaryNext<Op> {
    pub fn new(
        chain: Arc<[Arc<dyn BoundaryMiddleware<Op>>]>,
        terminal: Arc<dyn BoundaryTerminal<Op>>,
    ) -> Self {
        Self { chain, terminal }
    }

    pub fn run(self, input: Op::In) -> BoxFuture<'static, Result<Op::Out>> {
        Box::pin(async move {
            if let Some((head, rest)) = self.chain.split_first() {
                let next = BoundaryNext { chain: Arc::from(rest), terminal: self.terminal };
                head.handle(input, next).await
            } else {
                self.terminal.run(input).await
            }
        })
    }
}

/// Build the standard outer-then-inner boundary middleware chain.
/// Runtime-level middleware wraps per-agent middleware. Either half
/// may be a `Vec` or an `Arc<[...]>`.
pub fn chained<Op: Operation>(
    outer: impl Into<Arc<[Arc<dyn BoundaryMiddleware<Op>>]>>,
    inner: impl Into<Arc<[Arc<dyn BoundaryMiddleware<Op>>]>>,
    terminal: Arc<dyn BoundaryTerminal<Op>>,
) -> BoundaryNext<Op> {
    let outer: Arc<[Arc<dyn BoundaryMiddleware<Op>>]> = outer.into();
    let inner: Arc<[Arc<dyn BoundaryMiddleware<Op>>]> = inner.into();
    let mut v: Vec<Arc<dyn BoundaryMiddleware<Op>>> = Vec::with_capacity(outer.len() + inner.len());
    v.extend(outer.iter().cloned());
    v.extend(inner.iter().cloned());
    BoundaryNext::new(v.into(), terminal)
}

#[async_trait]
pub trait BoundaryTerminal<Op: Operation>: Send + Sync {
    async fn run(&self, input: Op::In) -> Result<Op::Out>;
}
