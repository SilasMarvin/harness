use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::Mutex;
use tokio::sync::Notify;

use crate::content::Content;
use crate::content::clone_content;
use crate::id::AgentId;

pub struct Delivery {
    pub from: AgentId,
    pub content: Content,
    pub correlation: Option<uuid::Uuid>,
    pub reply_to: Option<Address>,
}

impl Clone for Delivery {
    fn clone(&self) -> Self {
        Self {
            from: self.from,
            content: clone_content(&self.content),
            correlation: self.correlation,
            reply_to: self.reply_to.clone(),
        }
    }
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

#[derive(Clone, Debug)]
pub enum Signal {
    Deliver(Delivery),
    Interrupt,
}

/// A shared, in-process inbox. Signals pushed via an [`Address`]
/// land in a `VecDeque` that the owning [`crate::Session`] drains
/// for delivery to the policy. External observers can hold an
/// [`InboxListener`] to peek or wait for new pushes without
/// consuming anything.
pub struct Inbox {
    state: Arc<InboxState>,
}

struct InboxState {
    inner: Mutex<VecDeque<Signal>>,
    notify: Notify,
    closed: AtomicBool,
}

impl Inbox {
    pub fn new() -> Self {
        Self {
            state: Arc::new(InboxState {
                inner: Mutex::new(VecDeque::new()),
                notify: Notify::new(),
                closed: AtomicBool::new(false),
            }),
        }
    }

    /// Push a signal. Wakes every waiter.
    /// Returns `Err(Error::Closed)` if the inbox has been closed
    /// (typically because the owning agent finished).
    pub async fn push(&self, signal: Signal) -> crate::error::Result<()> {
        if self.state.closed.load(Ordering::SeqCst) {
            return Err(crate::error::Error::Closed);
        }
        self.state.inner.lock().await.push_back(signal);
        self.state.notify.notify_waiters();
        Ok(())
    }

    /// Pop the next signal (drains the queue). Only the owning
    /// [`crate::Session`] should call this.
    ///
    /// TODO: Let's make this and other inner mutation functions mutable so no one but the owner can
    /// mutate
    pub async fn recv(&self) -> Option<Signal> {
        loop {
            if let Some(signal) = self.pop_one().await {
                return Some(signal);
            }
            if self.state.closed.load(Ordering::SeqCst) {
                return None;
            }
            let notified = self.state.notify.notified();
            // Re-check after registering interest (avoids lost wakeup).
            if let Some(signal) = self.pop_one().await {
                return Some(signal);
            }
            notified.await;
        }
    }

    /// Try to pop without waiting. Returns None if empty.
    pub fn try_recv(&self) -> Option<Signal> {
        let pop = || self.state.inner.blocking_lock().pop_front();
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(pop)
        } else {
            pop()
        }
    }

    /// Get a cloneable, read-only handle to the inbox.
    pub fn listener(&self) -> InboxListener {
        InboxListener { state: self.state.clone() }
    }

    /// Mark the inbox closed. All pending and future `recv()` calls
    /// return None; further `push` calls return `Err(Closed)`.
    pub fn close(&self) {
        self.state.closed.store(true, Ordering::SeqCst);
        self.state.notify.notify_waiters();
    }

    async fn pop_one(&self) -> Option<Signal> {
        self.state.inner.lock().await.pop_front()
    }
}

impl Default for Inbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Inbox {
    fn clone(&self) -> Self {
        Self { state: self.state.clone() }
    }
}

/// Cloneable handle for sending signals to an agent's inbox. Many
/// addresses can exist per inbox; none of them can observe or drain
/// the queue — that is the [`InboxListener`]'s job.
#[derive(Clone)]
pub struct Address {
    pub id: AgentId,
    inbox: Inbox,
}

impl std::fmt::Debug for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Address").field("id", &self.id).finish()
    }
}

impl Address {
    pub async fn send(&self, signal: Signal) -> crate::error::Result<()> {
        self.inbox.push(signal).await
    }
}

/// A pre-built inbox paired with the [`Address`] other agents use
/// to reach it. Construct with [`Mailbox::create`], then split into
/// parts via [`Mailbox::into_parts`] to hand the [`Inbox`] to
/// `cx.spawn(agent).history(seed).inbox(mailbox).execute()` and use
/// the [`Address`] as a peer's delivery target.
pub struct Mailbox {
    inbox: Inbox,
    addr: Address,
}

impl Mailbox {
    pub fn create() -> Self {
        let inbox = Inbox::new();
        let addr = Address { id: AgentId::alloc(), inbox: inbox.clone() };
        Self { inbox, addr }
    }

    pub fn into_parts(self) -> (Inbox, Address) {
        (self.inbox, self.addr)
    }

    /// Reassemble a `Mailbox` from a previously-split `Inbox` and
    /// `Address`. The reverse of [`into_parts`](Self::into_parts).
    pub fn from_parts(inbox: Inbox, addr: Address) -> Self {
        Self { inbox, addr }
    }
}

/// Read-only, cloneable observer of an [`Inbox`]. Many listeners
/// can coexist for one inbox; none can mutate the queue. Observes
/// pushes without consuming — the owning [`crate::Session`] still
/// drains the queue to feed its policy.
///
/// All methods are async and deadlock-free: callers never hold a
/// lock or guard across an `await` point.
#[derive(Clone)]
pub struct InboxListener {
    state: Arc<InboxState>,
}

impl InboxListener {
    /// Snapshot of all currently queued signals (cloned). The
    /// inbox is unchanged after the call.
    pub async fn snapshot_async(&self) -> Vec<Signal> {
        self.state.inner.lock().await.iter().cloned().collect()
    }

    /// Oldest queued signal (cloned), or None if empty. Does not
    /// consume — the signal stays in the inbox.
    pub async fn try_recv_async(&self) -> Option<Signal> {
        self.state.inner.lock().await.front().cloned()
    }

    /// Wait until a signal matching `pred` is in the queue, then
    /// return a clone of the first match (searching from the front).
    pub async fn wait_for<F>(&self, pred: F) -> Option<Signal>
    where
        F: Fn(&Signal) -> bool,
    {
        loop {
            if let Some(s) = self.snapshot_async().await.into_iter().find(|s| pred(s)) {
                return Some(s);
            }
            self.await_change().await?;
        }
    }

    /// Wait for the next change (push or close). Returns None if
    /// the inbox was closed before any change. Held lock pattern:
    /// snapshot first (release lock), then await notify, then
    /// re-check on next loop iteration. No deadlock possible.
    async fn await_change(&self) -> Option<()> {
        if self.state.closed.load(Ordering::SeqCst) {
            return None;
        }
        let notified = self.state.notify.notified();
        if self.state.closed.load(Ordering::SeqCst) {
            return None;
        }
        notified.await;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::Text;

    #[test]
    fn mailbox_into_parts_round_trip() {
        let m = Mailbox::create();
        let (inbox, addr) = m.into_parts();
        // The address's id is allocated fresh on Mailbox::create;
        // just check that the split succeeded and the address carries one.
        let _ = addr.id;
        let _ = inbox;
    }

    #[tokio::test]
    async fn address_send_delivers_to_inbox() {
        let m = Mailbox::create();
        let (inbox, addr) = m.into_parts();
        addr.send(Signal::Deliver(Delivery {
            from: crate::id::AgentId::alloc(),
            content: vec![Box::new(Text { text: "hi".into() }) as Box<dyn crate::content::Block>],
            correlation: None,
            reply_to: None,
        }))
        .await
        .unwrap();
        let signal = inbox.recv().await.unwrap();
        match signal {
            Signal::Deliver(d) => assert_eq!(d.content.len(), 1),
            Signal::Interrupt => panic!("expected Deliver"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn listener_peeks_without_consuming() {
        let inbox = Inbox::new();
        let listener = inbox.listener();
        inbox.push(Signal::Interrupt).await.unwrap();
        inbox
            .push(Signal::Deliver(Delivery {
                from: crate::id::AgentId::alloc(),
                content: vec![
                    Box::new(Text { text: "hi".into() }) as Box<dyn crate::content::Block>
                ],
                correlation: None,
                reply_to: None,
            }))
            .await
            .unwrap();

        // Snapshot sees both signals, listener does not mutate.
        let snap = listener.snapshot_async().await;
        assert_eq!(snap.len(), 2);
        let snap = listener.snapshot_async().await;
        assert_eq!(snap.len(), 2);

        // The owner can drain the inbox; the listener's snapshot
        // also shrinks (same queue, different observers).
        assert!(matches!(inbox.recv().await, Some(Signal::Interrupt)));
        assert!(inbox.recv().await.is_some());
        assert!(listener.snapshot_async().await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn listener_wait_for_filters_by_predicate() {
        let inbox = Inbox::new();
        let listener = inbox.listener();
        inbox.push(Signal::Interrupt).await.unwrap();

        let waiter =
            tokio::spawn(
                async move { listener.wait_for(|s| matches!(s, Signal::Deliver(_))).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        inbox
            .push(Signal::Deliver(Delivery {
                from: crate::id::AgentId::alloc(),
                content: vec![
                    Box::new(Text { text: "hi".into() }) as Box<dyn crate::content::Block>
                ],
                correlation: None,
                reply_to: None,
            }))
            .await
            .unwrap();

        let got = waiter.await.unwrap().unwrap();
        assert!(matches!(got, Signal::Deliver(_)));
    }

    #[tokio::test]
    async fn close_makes_recv_return_none_and_push_err() {
        let inbox = Inbox::new();
        inbox.close();
        assert!(inbox.push(Signal::Interrupt).await.is_err());
        assert!(inbox.recv().await.is_none());
        assert!(inbox.listener().wait_for(|_| true).await.is_none());
    }
}
