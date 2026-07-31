//! Action-out seam to the harness. The frontend never writes into the harness
//! event stream; it submits deliveries and cancellations through this bridge.

use std::sync::Arc;

use harness_core::AgentId;
use harness_core::Content;
use harness_core::Harness;
use harness_core::HistorySnapshot;
use harness_core::mailbox::Address;
use harness_core::mailbox::Delivery;
use harness_core::mailbox::Signal;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// A typed failure from the bridge delivery pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeError {
    /// No live agent exists for the requested id when the operation starts.
    UnknownAgent,
    /// The resolved agent's inbox was closed before the push completed.
    MailboxClosed,
    /// The bridge queue or its drain task is no longer available.
    BridgeUnavailable,
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownAgent => write!(f, "unknown agent"),
            Self::MailboxClosed => write!(f, "agent mailbox closed"),
            Self::BridgeUnavailable => write!(f, "bridge unavailable"),
        }
    }
}

impl std::error::Error for BridgeError {}

/// Cloneable handle for sending actions to live agents.
///
/// Deliveries are submitted to an unbounded mpsc queue drained by one task.
/// [`Self::enqueue_delivery`] reports queue acceptance only. [`Self::deliver`]
/// waits for that same drain task to attempt exactly one inbox push.
/// [`Self::snapshot`] reads the live [`harness_core::AgentRef`] synchronously.
#[derive(Clone)]
pub struct HarnessBridge {
    pub(super) harness: Arc<Harness>,
    pub(super) tx: mpsc::UnboundedSender<BridgeCommand>,
}

/// Internal command sent over the bridge mpsc.
pub(super) enum BridgeCommand {
    Deliver {
        agent: AgentId,
        address: Address,
        delivery: Delivery,
        completion: Option<oneshot::Sender<Result<(), BridgeError>>>,
    },
    Cancel {
        agent: AgentId,
    },
}

impl HarnessBridge {
    /// Construct a bridge paired with its drain receiver. The caller (the TUI
    /// runtime) is expected to spawn the drain task on its tokio runtime.
    pub(super) fn new(harness: Arc<Harness>) -> (Self, mpsc::UnboundedReceiver<BridgeCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { harness, tx }, rx)
    }

    /// Resolve `agent` and enqueue a delivery. Success means only that the
    /// bridge queue accepted the command; it does not mean the inbox accepted
    /// the delivery.
    pub fn enqueue_delivery(&self, agent: AgentId, content: Content) -> Result<(), BridgeError> {
        let Some(agent_ref) = self.harness.agent(agent) else {
            return Err(BridgeError::UnknownAgent);
        };
        let command = BridgeCommand::Deliver {
            agent,
            address: agent_ref.address(),
            delivery: Delivery { from: agent, content, correlation: None, reply_to: None },
            completion: None,
        };
        self.tx.send(command).map_err(|_| BridgeError::BridgeUnavailable)
    }

    /// Resolve `agent`, enqueue a delivery, and wait for the drain task to
    /// attempt one inbox push. Dropping the returned future after queueing does
    /// not remove the queued command; the drain still performs the push.
    pub async fn deliver(&self, agent: AgentId, content: Content) -> Result<(), BridgeError> {
        let Some(agent_ref) = self.harness.agent(agent) else {
            return Err(BridgeError::UnknownAgent);
        };
        let (completion_tx, completion_rx) = oneshot::channel();
        let command = BridgeCommand::Deliver {
            agent,
            address: agent_ref.address(),
            delivery: Delivery { from: agent, content, correlation: None, reply_to: None },
            completion: Some(completion_tx),
        };
        self.tx.send(command).map_err(|_| BridgeError::BridgeUnavailable)?;
        completion_rx.await.map_err(|_| BridgeError::BridgeUnavailable)?
    }

    /// Queue a cancel for `agent`. Cancellation remains fire-and-forget.
    pub fn cancel(&self, agent: AgentId) {
        let _ = self.tx.send(BridgeCommand::Cancel { agent });
    }

    /// Read the live history snapshot synchronously. Returns `None` if the
    /// agent has finished or never existed.
    pub fn snapshot(&self, agent: AgentId) -> Option<Arc<HistorySnapshot>> {
        self.harness.agent(agent).map(|a| a.snapshot())
    }
}

/// Spawn the bridge drain task. Commands are processed serially, preserving
/// queue order for sequentially enqueued deliveries.
pub(super) fn spawn_drain(
    harness: Arc<Harness>,
    mut rx: mpsc::UnboundedReceiver<BridgeCommand>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                BridgeCommand::Deliver { agent, address, delivery, completion } => {
                    let result = match address.send(Signal::Deliver(delivery)).await {
                        Ok(()) => Ok(()),
                        Err(_) => Err(BridgeError::MailboxClosed),
                    };
                    if let Some(completion) = completion {
                        if completion.send(result).is_err() {
                            tracing::debug!(
                                agent = agent.as_u64(),
                                "bridge delivery caller no longer awaits completion"
                            );
                        }
                    } else if let Err(error) = result {
                        tracing::warn!(
                            error = %error,
                            agent = agent.as_u64(),
                            "bridge delivery failed"
                        );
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures::poll;
    use harness_core::Agent;
    use harness_core::Harness;
    use harness_core::HarnessBuilder;
    use harness_core::Interactive;
    use harness_core::Mailbox;
    use harness_core::Message;
    use harness_core::Policy;
    use harness_core::Session;
    use harness_core::Text;
    use harness_core::mailbox::Inbox;
    use harness_core::mailbox::InboxListener;
    use tokio::sync::Notify;

    use super::*;

    fn content(text: &str) -> Content {
        vec![Box::new(Text { text: text.to_owned() })]
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enqueue_reports_queue_acceptance_and_closed_queue() {
        let harness = Arc::new(HarnessBuilder::new().build());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        let unknown = AgentId::alloc();
        assert_eq!(bridge.enqueue_delivery(unknown, content("x")), Err(BridgeError::UnknownAgent));

        drop(rx);
        assert_eq!(
            bridge.enqueue_delivery(AgentId::alloc(), content("x")),
            Err(BridgeError::UnknownAgent)
        );

        let handle = harness
            .spawn(
                Agent::new(Arc::new(NoopProvider), Arc::new(Interactive)),
                harness_core::Seed::Prompt("x".into()),
            )
            .execute()
            .await
            .unwrap();
        let id = handle.id;
        assert_eq!(bridge.enqueue_delivery(id, content("x")), Err(BridgeError::BridgeUnavailable));
        let _ = handle.address().send(Signal::Interrupt).await;
        let _ = handle.join().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deliver_reports_unknown_and_unavailable_when_drain_is_gone() {
        let harness = Arc::new(HarnessBuilder::new().build());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        assert_eq!(
            bridge.deliver(AgentId::alloc(), content("x")).await,
            Err(BridgeError::UnknownAgent)
        );

        let (handle, _inbox, _listener, gate) = held_agent(&harness).await;
        let mut delivery = Box::pin(bridge.deliver(handle.id, content("x")));
        assert!(matches!(poll!(delivery.as_mut()), std::task::Poll::Pending));
        drop(rx);
        assert_eq!(delivery.await, Err(BridgeError::BridgeUnavailable));

        gate.notify_one();
        let _ = handle.join().await;
    }

    async fn held_agent(
        harness: &Arc<Harness>,
    ) -> (harness_core::AgentHandle, Inbox, InboxListener, Arc<Notify>) {
        let (inbox, address) = Mailbox::create().into_parts();
        let inbox_control = inbox.clone();
        let listener = inbox.listener();
        let gate = Arc::new(Notify::new());
        let handle = harness
            .spawn(
                Agent::new(Arc::new(NoopProvider), Arc::new(HoldPolicy { gate: gate.clone() })),
                harness_core::Seed::Prompt("seed".into()),
            )
            .inbox(Mailbox::from_parts(inbox, address))
            .execute()
            .await
            .unwrap();
        (handle, inbox_control, listener, gate)
    }

    struct HoldPolicy {
        gate: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Policy for HoldPolicy {
        async fn run(&self, _session: Session) -> harness_core::Result<Arc<Message>> {
            self.gate.notified().await;
            Ok(Arc::new(Message::assistant("done")))
        }
    }

    async fn listener_texts(listener: &InboxListener) -> Vec<String> {
        listener
            .snapshot_async()
            .await
            .into_iter()
            .filter_map(|signal| match signal {
                Signal::Deliver(delivery) => delivery
                    .content
                    .first()
                    .and_then(|block| block.as_any().downcast_ref::<Text>())
                    .map(|text| text.text.clone()),
                Signal::Interrupt => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enqueue_success_only_means_queue_acceptance() {
        let harness = Arc::new(HarnessBuilder::new().build());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        let (handle, _inbox, listener, gate) = held_agent(&harness).await;
        assert_eq!(bridge.enqueue_delivery(handle.id, content("queued")), Ok(()));
        assert!(listener_texts(&listener).await.is_empty());
        gate.notify_one();
        let _ = handle.join().await;
        drop(rx);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deliver_accepts_once_and_preserves_queue_order() {
        let harness = Arc::new(HarnessBuilder::new().build());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        let (handle, _inbox, listener, gate) = held_agent(&harness).await;
        let drain = spawn_drain(harness.clone(), rx);

        assert_eq!(bridge.enqueue_delivery(handle.id, content("a")), Ok(()));
        assert_eq!(bridge.deliver(handle.id, content("b")).await, Ok(()));
        assert_eq!(listener_texts(&listener).await, vec!["a", "b"]);

        gate.notify_one();
        let _ = handle.join().await;
        drop(bridge);
        let _ = drain.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deliver_pushes_exactly_once() {
        let harness = Arc::new(HarnessBuilder::new().build());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        let (handle, _inbox, listener, gate) = held_agent(&harness).await;
        let drain = spawn_drain(harness.clone(), rx);

        assert_eq!(bridge.deliver(handle.id, content("once")).await, Ok(()));
        assert_eq!(listener_texts(&listener).await, vec!["once"]);
        drop(handle);
        gate.notify_one();
        drop(bridge);
        let _ = drain.await;
        assert_eq!(listener_texts(&listener).await, vec!["once"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropping_waiter_does_not_cancel_queued_delivery() {
        let harness = Arc::new(HarnessBuilder::new().build());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        let (handle, _inbox, listener, gate) = held_agent(&harness).await;
        let drain = spawn_drain(harness.clone(), rx);

        let mut delivery = Box::pin(bridge.deliver(handle.id, content("after-drop")));
        assert!(matches!(poll!(delivery.as_mut()), std::task::Poll::Pending));
        drop(delivery);
        assert_eq!(listener_texts(&listener).await, Vec::<String>::new());

        let observed = tokio::time::timeout(
            Duration::from_secs(1),
            listener.wait_for(|signal| match signal {
                Signal::Deliver(delivery) => delivery
                    .content
                    .first()
                    .and_then(|block| block.as_any().downcast_ref::<Text>())
                    .is_some_and(|text| text.text == "after-drop"),
                Signal::Interrupt => false,
            }),
        )
        .await
        .expect("queued delivery was not attempted")
        .expect("inbox closed before queued delivery arrived");
        assert!(matches!(observed, Signal::Deliver(_)));
        assert_eq!(listener_texts(&listener).await, vec!["after-drop"]);

        gate.notify_one();
        let _ = handle.join().await;
        drop(bridge);
        let _ = drain.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deliver_reports_mailbox_closed_after_queueing() {
        let harness = Arc::new(HarnessBuilder::new().build());
        let (bridge, rx) = HarnessBridge::new(harness.clone());
        let (handle, inbox, _listener, gate) = held_agent(&harness).await;
        let mut delivery = Box::pin(bridge.deliver(handle.id, content("closed")));
        assert!(matches!(poll!(delivery.as_mut()), std::task::Poll::Pending));
        inbox.close();
        let drain = spawn_drain(harness.clone(), rx);
        assert_eq!(delivery.await, Err(BridgeError::MailboxClosed));
        gate.notify_one();
        let _ = handle.join().await;
        drop(bridge);
        let _ = drain.await;
    }

    struct NoopProvider;

    impl harness_core::Provider for NoopProvider {
        fn complete(
            &self,
            _request: harness_core::provider::Request,
        ) -> futures::stream::BoxStream<'static, harness_core::ProviderEvent> {
            Box::pin(futures::stream::once(async {
                harness_core::ProviderEvent::Done {
                    content: vec![Box::new(Text { text: "ok".into() })],
                    stop: harness_core::StopReason::EndTurn,
                    usage: harness_core::Usage { input_tokens: 0, output_tokens: 0 },
                }
            }))
        }
    }
}
