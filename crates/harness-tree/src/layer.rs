//! [`TreeLayer`]: the spawn middleware that watches a resumed parent's open links again.

use std::sync::Arc;
use std::sync::Weak;

use async_trait::async_trait;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::Result;
use harness_core::Spawn;
use harness_core::SpawnReq;
use parking_lot::Mutex;

use crate::node::Shared;
use crate::service::Watched;

/// Spawn middleware that makes an agent resumed with open links watch them again, so a cancel of
/// the resumed parent still reaches the children it linked in an earlier run.
///
/// Create it before the runtime, install it with
/// [`layer_spawn`](harness_core::HarnessBuilder::layer_spawn), and pass it to
/// [`TreeConfig::new`](crate::TreeConfig::new). [`TreeNode::start`](crate::TreeNode::start) binds
/// it to the node once the node has recovered, and fails if the runtime does not run it. Until it
/// is bound, every resume but the service's own fails with [`Error::InvalidSpawn`], because a
/// parent resumed then would not be watched. A failed start leaves it unbound, ready for a retry.
pub struct TreeLayer {
    binding: Mutex<Binding>,
}

enum Binding {
    Unbound,
    /// A node is starting its service agent `service`; `seen` once its spawn ran through here.
    Starting {
        service: AgentId,
        seen: bool,
    },
    Bound(Weak<Shared>),
}

impl TreeLayer {
    /// An unbound layer.
    pub fn new() -> Arc<Self> {
        Arc::new(Self { binding: Mutex::new(Binding::Unbound) })
    }

    /// Claim the layer for the node whose service agent is `service`. Fails while another node
    /// that is running or starting holds it.
    pub(crate) fn begin(&self, service: AgentId) -> Result<()> {
        let mut binding = self.binding.lock();
        let held = match &*binding {
            Binding::Unbound => false,
            Binding::Starting { .. } => true,
            Binding::Bound(node) => node.strong_count() > 0,
        };
        if held {
            return Err(Error::InvalidSpawn(
                "the TreeLayer is already bound to a tree service".into(),
            ));
        }
        *binding = Binding::Starting { service, seen: false };
        Ok(())
    }

    /// Whether the claiming node's service agent was spawned through this layer.
    pub(crate) fn saw_service(&self) -> bool {
        matches!(*self.binding.lock(), Binding::Starting { seen: true, .. })
    }

    pub(crate) fn bind(&self, shared: &Arc<Shared>) {
        *self.binding.lock() = Binding::Bound(Arc::downgrade(shared));
    }

    /// Release a claim whose start failed.
    pub(crate) fn release(&self) {
        let mut binding = self.binding.lock();
        if matches!(*binding, Binding::Starting { .. }) {
            *binding = Binding::Unbound;
        }
    }
}

#[async_trait]
impl Middleware<Spawn> for TreeLayer {
    async fn handle(&self, mut req: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let id = req.inbox().map(|mailbox| mailbox.id());
        let resumed = req.resumed().is_some();
        let shared = match &mut *self.binding.lock() {
            Binding::Starting { service, seen } if id == Some(*service) => {
                *seen = true;
                None
            }
            Binding::Bound(node) => node.upgrade(),
            _ if resumed => {
                return Err(Error::InvalidSpawn(
                    "the TreeLayer is not bound: start its TreeNode before resuming agents".into(),
                ));
            }
            _ => None,
        };
        if let (Some(shared), Some(id), true) = (shared, id, resumed) {
            if shared.state.lock().has_watched(id) {
                req.agent = req.agent.map_policy(|inner| Arc::new(Watched { shared, inner }));
            }
        }
        next.run(req).await
    }
}
