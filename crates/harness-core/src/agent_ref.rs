//! Non-consuming handle to a live agent. Returned by
//! [`crate::Harness::agent`] so observers (frontends, tests) can act
//! on an agent without holding its [`crate::AgentHandle`].
//!
//! `AgentRef` is created when the agent is spawned and removed by the
//! join task after `AgentFinished` is emitted. `Harness::agent` then
//! returns `None` for that id.

use std::sync::Arc;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::mailbox::Address;
use crate::session::HistorySnapshot;

#[derive(Clone)]
pub struct AgentRef {
    cancel: CancellationToken,
    address: Address,
    snapshot_rx: watch::Receiver<HistorySnapshot>,
}

impl AgentRef {
    pub(crate) fn new(
        cancel: CancellationToken,
        address: Address,
        snapshot_rx: watch::Receiver<HistorySnapshot>,
    ) -> Self {
        Self { cancel, address, snapshot_rx }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn address(&self) -> Address {
        self.address.clone()
    }

    pub fn snapshot(&self) -> Arc<HistorySnapshot> {
        Arc::new(self.snapshot_rx.borrow().clone())
    }
}
