//! The service agent's policy and provider, and the policy wrapper that re-arms a parent's watcher.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::Block;
use harness_core::Delivery;
use harness_core::Error;
use harness_core::Message;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderError;
use harness_core::ProviderEvent;
use harness_core::Request;
use harness_core::Result;
use harness_core::Session;
use harness_core::Signal;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::node::Shared;
use crate::protocol::CancelChild;
use crate::protocol::ChildFinished;
use crate::protocol::Rejected;
use crate::protocol::SpawnChild;

/// Serves protocol requests one at a time, once the service has recovered, until the runtime shuts
/// down or recording an event fails. Requests that arrive while it recovers wait in its inbox, so
/// no handler sees a partly recovered state. Interrupts are ignored.
pub(crate) struct TreeService {
    pub(crate) shared: Arc<Shared>,
    /// Told once the service's context is available.
    pub(crate) ready: Mutex<Option<oneshot::Sender<()>>>,
}

#[async_trait]
impl Policy for TreeService {
    async fn run(&self, mut session: Session) -> Result<Arc<Message>> {
        let _stopped = self.shared.stopped.clone().drop_guard();
        let _ = self.shared.cx.set(session.cx().clone());
        if let Some(ready) = self.ready.lock().take() {
            let _ = ready.send(());
        }
        let failed = self.shared.failed.clone();
        let cancelled = session.cx().cancel_token();
        tokio::select! {
            biased;
            _ = failed.cancelled() => {
                let failure = self.shared.failure.lock().take();
                return Err(failure.unwrap_or_else(|| self.shared.stopped_error()));
            }
            _ = cancelled.cancelled() => return Err(Error::Cancelled),
            _ = self.shared.recovered.cancelled() => {}
        }
        loop {
            let signal = tokio::select! {
                biased;
                _ = failed.cancelled() => {
                    let failure = self.shared.failure.lock().take();
                    return Err(failure.unwrap_or_else(|| self.shared.stopped_error()));
                }
                signal = session.next_signal() => signal?,
            };
            match signal {
                Signal::Deliver(delivery) => self.serve(delivery).await,
                Signal::Interrupt => {}
            }
        }
    }
}

impl TreeService {
    async fn serve(&self, delivery: Delivery) {
        let shared = &self.shared;
        let from = delivery.from();
        let request = delivery.content().first().map(|b| b.as_any());
        let answer = if let Some(r) = request.and_then(|r| r.downcast_ref::<SpawnChild>()) {
            shared.on_spawn(r.clone()).await.map(either)
        } else if let Some(r) = request.and_then(|r| r.downcast_ref::<CancelChild>()) {
            shared.on_cancel(from, r.child).await.map(either)
        } else if let Some(r) = request.and_then(|r| r.downcast_ref::<ChildFinished>()) {
            shared.on_child_finished(from, r.clone()).await.map(either)
        } else {
            Ok(Box::new(Rejected { reason: "not a harness-tree request".into() }) as Box<dyn Block>)
        };
        // This service's own failure gets no reply: the requester retries once it restarts.
        let Ok(reply) = answer else { return };
        if delivery.reply_to().is_some() {
            // A lost reply is the requester's to retry.
            let _ = shared.cx().reply(&delivery, vec![reply]).await;
        }
    }
}

fn either<T: Block, R: Block>(reply: std::result::Result<T, R>) -> Box<dyn Block> {
    match reply {
        Ok(reply) => Box::new(reply),
        Err(rejected) => Box::new(rejected),
    }
}

/// The service agent's provider: a tree service never calls a model.
pub(crate) struct Unsupported;

impl Provider for Unsupported {
    fn complete(&self, _request: Request) -> BoxStream<'static, ProviderEvent> {
        let error = ProviderError::unsupported("a harness-tree service never calls a model");
        futures::stream::iter([ProviderEvent::Error(error)]).boxed()
    }
}

/// Watches the agent's open links, then runs `inner`.
pub(crate) struct Watched {
    pub(crate) shared: Arc<Shared>,
    pub(crate) inner: Arc<dyn Policy>,
}

#[async_trait]
impl Policy for Watched {
    async fn run(&self, session: Session) -> Result<Arc<Message>> {
        self.shared.watch(session.cx());
        self.inner.run(session).await
    }
}
