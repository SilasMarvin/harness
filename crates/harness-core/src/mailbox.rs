use tokio::sync::mpsc;

use crate::content::Content;
use crate::id::AgentId;

pub struct Delivery {
    pub from: AgentId,
    pub content: Content,
    pub correlation: Option<uuid::Uuid>,
    pub reply_to: Option<Address>,
}

impl std::fmt::Debug for Delivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delivery")
            .field("from", &self.from)
            .field("content_blocks", &self.content.len())
            .field("correlation", &self.correlation)
            .field("reply_to", &self.reply_to.as_ref().map(|a| a.id))
            .finish()
    }
}

#[derive(Debug)]
pub enum Signal {
    Deliver(Delivery),
    Interrupt,
}

#[derive(Clone)]
pub struct Address {
    pub id: AgentId,
    pub(crate) tx: mpsc::Sender<Signal>,
}

impl std::fmt::Debug for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Address").field("id", &self.id).finish()
    }
}

impl Address {
    pub async fn send(&self, signal: Signal) -> crate::error::Result<()> {
        self.tx.send(signal).await.map_err(|_| crate::error::Error::Closed)
    }

    pub fn try_send(&self, signal: Signal) -> crate::error::Result<()> {
        self.tx.try_send(signal).map_err(|_| crate::error::Error::Closed)
    }
}

pub fn mailbox(capacity: usize) -> (mpsc::Sender<Signal>, mpsc::Receiver<Signal>) {
    mpsc::channel(capacity)
}
