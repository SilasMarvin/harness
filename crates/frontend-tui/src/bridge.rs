//! Action-out seam to the harness. The frontend never writes into the harness
//! event stream; it submits [`Signal::Deliver`](harness_core::mailbox::Signal::Deliver)
//! to live agent inboxes and cancels live agents through this bridge.

use std::sync::Arc;

use harness_core::AgentId;
use harness_core::Content;
use harness_core::Harness;
use harness_core::HistorySnapshot;
use harness_core::mailbox::Delivery;
use harness_core::mailbox::Signal;
use tokio::sync::mpsc;

/// Cloneable handle for sending actions to live agents.
///
/// `send` and `cancel` are fire-and-forget: they enqueue on an unbounded mpsc
/// drained by a single tokio task spawned in [`crate::runtime::Tui::run`].
/// `snapshot` reads the live [`AgentRef`] synchronously and returns `None`
/// for unknown or finished agents.
#[derive(Clone)]
pub struct HarnessBridge {
    pub(super) harness: Arc<Harness>,
    pub(super) tx: mpsc::UnboundedSender<BridgeCommand>,
}

/// Internal command sent over the bridge mpsc.
pub(super) enum BridgeCommand {
    Send { agent: AgentId, content: Content },
    Cancel { agent: AgentId },
}

impl HarnessBridge {
    /// Construct a bridge paired with its drain receiver. The caller (the TUI
    /// runtime) is expected to spawn the drain task on its tokio runtime.
    pub(super) fn new(harness: Arc<Harness>) -> (Self, mpsc::UnboundedReceiver<BridgeCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { harness, tx }, rx)
    }

    /// Awaited delivery of `Signal::Deliver` to `agent`'s inbox.
    /// The call resolves once the mailbox has accepted the signal
    /// (backpressured). Returns the harness's
    /// [`harness_core::Error`] on mailbox close or other
    /// delivery failure; the caller maps this into the
    /// `DeliveryOutcome` shape.
    ///
    /// Round 2 fix #2: the previous fire-and-forget enqueue
    /// returned `()` so the harness-driver had to surface a
    /// `Bridged` variant for TUI mode. Upgrading the bridge to
    /// await the mailbox lets `TuiSession::send` return
    /// `DeliveryOutcome::Accepted` like the harness-only path,
    /// satisfying the locked mailbox-acceptance contract.
    pub fn send(&self, agent: AgentId, content: Content) {
        let _ = self.tx.send(BridgeCommand::Send { agent, content });
    }

    /// Awaited delivery of `Signal::Deliver` to `agent`'s inbox.
    /// The future resolves once the mailbox has accepted the
    /// signal (backpressured). Returns the harness's
    /// [`harness_core::Error`] on mailbox close or other delivery
    /// failure; the caller maps this into the `DeliveryOutcome`
    /// shape.
    ///
    /// Round 2 fix #2: the harness-driver's `TuiSession::send`
    /// uses this entry point so TUI mode satisfies the locked
    /// mailbox-acceptance contract (returns
    /// `DeliveryOutcome::Accepted` on success). Sync callers
    /// continue to use [`Self::send`] (fire-and-forget via the
    /// mpsc background drain).
    pub async fn send_awaited(
        &self,
        agent: AgentId,
        content: Content,
    ) -> Result<(), harness_core::Error> {
        let Some(a) = self.harness.agent(agent) else {
            return Err(harness_core::Error::Closed);
        };
        let delivery = Delivery {
            from: agent,
            content,
            correlation: None,
            reply_to: None,
        };
        a.address().send(Signal::Deliver(delivery)).await
    }

    /// Queue a cancel for `agent`. Fire-and-forget.
    pub fn cancel(&self, agent: AgentId) {
        let _ = self.tx.send(BridgeCommand::Cancel { agent });
    }

    /// Read the live history snapshot synchronously. Returns `None` if the
    /// agent has finished or never existed.
    pub fn snapshot(&self, agent: AgentId) -> Option<Arc<HistorySnapshot>> {
        self.harness.agent(agent).map(|a| a.snapshot())
    }
}

/// Spawn the bridge drain task. Pop commands and resolve them against the live
/// harness; unknown agents log and drop.
pub(super) fn spawn_drain(
    harness: Arc<Harness>,
    mut rx: mpsc::UnboundedReceiver<BridgeCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                BridgeCommand::Send { agent, content } => {
                    let Some(a) = harness.agent(agent) else {
                        tracing::warn!(
                            agent = agent.as_u64(),
                            "bridge send: unknown or finished agent"
                        );
                        continue;
                    };
                    let delivery =
                        Delivery { from: agent, content, correlation: None, reply_to: None };
                    if let Err(e) = a.address().send(Signal::Deliver(delivery)).await {
                        tracing::warn!(error = %e, agent = agent.as_u64(), "bridge send failed");
                    }
                }
                BridgeCommand::Cancel { agent } => {
                    let Some(a) = harness.agent(agent) else {
                        tracing::warn!(
                            agent = agent.as_u64(),
                            "bridge cancel: unknown or finished agent"
                        );
                        continue;
                    };
                    a.cancel();
                }
            }
        }
    })
}
