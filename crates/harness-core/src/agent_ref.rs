//! Non-consuming handle to a live agent. Returned by
//! [`crate::Harness::agent`] so observers (frontends, tests) can act
//! on an agent without holding its [`crate::AgentHandle`].
//!
//! `AgentRef` is created when the agent is spawned and removed by the
//! join task after `AgentFinished` is emitted. `Harness::agent` then
//! returns `None` for that id.

use std::sync::Arc;

use tokio::sync::watch;

use crate::cancel::CancelToken;
use crate::error::CancelReason;
use crate::mailbox::Address;
use crate::session::HistorySnapshot;

#[derive(Clone)]
pub struct AgentRef {
    cancel: CancelToken,
    address: Address,
    snapshot_rx: watch::Receiver<HistorySnapshot>,
}

impl AgentRef {
    pub(crate) fn new(
        cancel: CancelToken,
        address: Address,
        snapshot_rx: watch::Receiver<HistorySnapshot>,
    ) -> Self {
        Self { cancel, address, snapshot_rx }
    }

    /// Cancel the agent with [`CancelReason::UserRequested`].
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Cancel the agent with an explicit reason. Used by the driver's
    /// `request_cancel` so the session's `Error::Cancelled` carries
    /// the reason the caller supplied.
    pub fn cancel_with(&self, reason: CancelReason) {
        self.cancel.cancel_with(reason);
    }

    pub fn address(&self) -> Address {
        self.address.clone()
    }

    pub fn snapshot(&self) -> Arc<HistorySnapshot> {
        Arc::new(self.snapshot_rx.borrow().clone())
    }
}
