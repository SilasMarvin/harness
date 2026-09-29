//! Agent messaging: the [`Signal`]s agents exchange, the inbox each agent drains, and the handles
//! used to reach it.
//!
//! Every agent has an inbox registered with the runtime's [`Router`] under its [`AgentId`]. Senders
//! hold an [`Address`] (an id plus the router), so delivery never assumes the recipient lives in
//! this process. The router hands each signal to the recipient's [`Endpoint`], the push side of
//! its inbox.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::content::Content;
use crate::content::clone_content;
use crate::error::Error;
use crate::error::Result;
use crate::id::AgentId;
use crate::router::Router;

/// A message for an agent. Deliveries built in this process by [`Cx::send`](crate::Cx::send),
/// [`Cx::request`](crate::Cx::request), [`Cx::reply`](crate::Cx::reply), and
/// [`Harness::send`](crate::Harness::send) carry the sending agent as `from` (`None` from outside
/// any agent). A deserialized delivery carries whatever `from` its sender wrote: authenticating
/// senders across processes is the job of the [`Router`] or transport that delivers it.
#[derive(Debug, Serialize, Deserialize)]
pub struct Delivery {
    from: Option<AgentId>,
    content: Content,
    correlation: Option<Uuid>,
    reply_to: Option<AgentId>,
}

impl Delivery {
    pub(crate) fn new(
        from: Option<AgentId>,
        content: Content,
        correlation: Option<Uuid>,
        reply_to: Option<AgentId>,
    ) -> Self {
        Self { from, content, correlation, reply_to }
    }

    /// The sending agent; `None` when sent from outside any agent.
    pub fn from(&self) -> Option<AgentId> {
        self.from
    }

    /// The delivered content.
    pub fn content(&self) -> &Content {
        &self.content
    }

    /// The delivered content, by value.
    pub fn into_content(self) -> Content {
        self.content
    }

    /// Pairs a request with its reply.
    pub fn correlation(&self) -> Option<Uuid> {
        self.correlation
    }

    /// The agent expecting a reply, if the sender asked for one.
    pub fn reply_to(&self) -> Option<AgentId> {
        self.reply_to
    }
}

impl Clone for Delivery {
    fn clone(&self) -> Self {
        Self {
            from: self.from,
            content: clone_content(&self.content),
            correlation: self.correlation,
            reply_to: self.reply_to,
        }
    }
}

/// What an agent's inbox receives.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "signal", rename_all = "snake_case")]
pub enum Signal {
    /// A message.
    Deliver(Delivery),
    /// A request to stop, interpreted by the agent's policy.
    Interrupt,
}

pub(crate) struct InboxShared {
    state: Mutex<InboxState>,
    notify: Notify,
}

struct InboxState {
    queue: VecDeque<Signal>,
    /// Requests awaiting a reply, keyed by correlation. Correlations are UUIDv7s, so the map is
    /// in request order and `finish` fails pending requests in the order they were made.
    pending: BTreeMap<Uuid, oneshot::Sender<Delivery>>,
    /// No more signals are queued. Replies to pending requests are still handed over.
    closed: bool,
    /// The agent has stopped: nothing is accepted, and no request can await a reply.
    finished: bool,
}

impl InboxShared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(InboxState {
                queue: VecDeque::new(),
                pending: BTreeMap::new(),
                closed: false,
                finished: false,
            }),
            notify: Notify::new(),
        })
    }

    /// A reply whose correlation matches a pending request completes that request, even after
    /// [`close`](Self::close); everything else is queued. A request is never taken for a reply,
    /// even one an agent sent to itself, which shares its pending request's correlation.
    fn push(&self, signal: Signal) -> Result<()> {
        let mut state = self.state.lock();
        let signal = match signal {
            Signal::Deliver(d) if d.reply_to.is_some() => Signal::Deliver(d),
            Signal::Deliver(d) => match d.correlation.and_then(|c| state.pending.remove(&c)) {
                Some(waiter) => match waiter.send(d) {
                    Ok(()) => return Ok(()),
                    Err(d) => Signal::Deliver(d),
                },
                None => Signal::Deliver(d),
            },
            Signal::Interrupt => Signal::Interrupt,
        };
        if state.closed {
            return Err(Error::Closed);
        }
        state.queue.push_back(signal);
        drop(state);
        self.notify.notify_waiters();
        Ok(())
    }

    /// Stop queueing signals. Queued signals are still drained, and pending requests still
    /// receive their replies.
    pub(crate) fn close(&self) {
        self.state.lock().closed = true;
        self.notify.notify_waiters();
    }

    /// Close the inbox and fail every pending request, for an agent that has stopped.
    pub(crate) fn finish(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.finished = true;
        state.pending.clear();
        drop(state);
        self.notify.notify_waiters();
    }

    async fn recv(&self) -> Option<Signal> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock();
                if let Some(signal) = state.queue.pop_front() {
                    return Some(signal);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub(crate) async fn wait_for_signal(&self) -> Result<()> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock();
                if !state.queue.is_empty() {
                    return Ok(());
                }
                if state.closed {
                    return Err(Error::Closed);
                }
            }
            notified.await;
        }
    }

    pub(crate) fn expect_reply(self: &Arc<Self>, correlation: Uuid) -> Result<PendingReply> {
        let (tx, rx) = oneshot::channel();
        let mut state = self.state.lock();
        if state.finished {
            return Err(Error::Closed);
        }
        state.pending.insert(correlation, tx);
        Ok(PendingReply { inbox: self.clone(), correlation, rx })
    }
}

/// A registered request awaiting its reply. Dropping it withdraws the request, so a late reply is
/// queued as an ordinary delivery.
pub(crate) struct PendingReply {
    inbox: Arc<InboxShared>,
    correlation: Uuid,
    rx: oneshot::Receiver<Delivery>,
}

impl PendingReply {
    pub(crate) async fn wait(&mut self) -> Result<Delivery> {
        (&mut self.rx).await.map_err(|_| Error::Closed)
    }
}

impl Drop for PendingReply {
    fn drop(&mut self) {
        self.inbox.state.lock().pending.remove(&self.correlation);
    }
}

/// The receiving side of an agent's inbox, owned by its [`crate::Session`].
pub(crate) struct Inbox {
    shared: Arc<InboxShared>,
}

impl Inbox {
    fn new() -> Self {
        Self { shared: InboxShared::new() }
    }

    pub(crate) fn shared(&self) -> &Arc<InboxShared> {
        &self.shared
    }

    /// Next signal, waiting for one. `None` once the inbox is closed and drained.
    pub(crate) async fn recv(&self) -> Option<Signal> {
        self.shared.recv().await
    }

    pub(crate) fn try_recv(&self) -> Option<Signal> {
        self.shared.state.lock().queue.pop_front()
    }
}

/// The push side of a local inbox. A [`Router`] holds one per registered agent and hands it
/// every signal addressed to that agent.
#[derive(Clone)]
pub struct Endpoint {
    shared: Arc<InboxShared>,
}

impl Endpoint {
    /// Hand `signal` to the inbox. Fails with [`Error::Closed`] once the agent has finished or
    /// its inbox was closed, unless `signal` is the reply to one of the agent's pending
    /// [`Cx::request`](crate::Cx::request)s.
    pub fn push(&self, signal: Signal) -> Result<()> {
        self.shared.push(signal)
    }
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint").finish_non_exhaustive()
    }
}

/// How to reach an agent: its id and the router that delivers to it.
#[derive(Clone)]
pub struct Address {
    id: AgentId,
    router: Arc<dyn Router>,
}

impl Address {
    pub(crate) fn new(id: AgentId, router: Arc<dyn Router>) -> Self {
        Self { id, router }
    }

    /// The agent's id.
    pub fn id(&self) -> AgentId {
        self.id
    }

    /// Route `signal` to the agent. [`Delivery`] has no public constructor, so this sends
    /// [`Signal::Interrupt`] or forwards an existing delivery unchanged. Use
    /// [`Cx::send`](crate::Cx::send) or [`Harness::send`](crate::Harness::send) to send content.
    ///
    /// Both [`Error::Closed`] and [`Error::UnknownAgent`] mean the agent is gone (or, for an
    /// unspawned [`Mailbox`], was never going to run). [`Error::Unreachable`] means it
    /// could not be reached and may still be running.
    pub async fn send(&self, signal: Signal) -> Result<()> {
        self.router.deliver(self.id, signal).await
    }
}

impl std::fmt::Debug for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Address").field("id", &self.id).finish()
    }
}

/// An inbox reserved ahead of a spawn, so peers can be given its [`Address`] before the agent
/// exists. Reserve one under a fresh id with [`Harness::mailbox`](crate::Harness::mailbox) or
/// [`Cx::mailbox`](crate::Cx::mailbox), or under a chosen id with
/// [`Harness::reserve`](crate::Harness::reserve); the id is registered with the router
/// immediately, so signals sent before the spawn are queued. Pass it to
/// [`SpawnBuilder::inbox`](crate::SpawnBuilder::inbox) and the spawned agent takes this id.
/// Dropping an unspawned mailbox closes it and unregisters the id.
pub struct Mailbox {
    id: AgentId,
    inbox: Option<Inbox>,
    router: Arc<dyn Router>,
    /// The id was chosen by the caller rather than generated, so it may already have a journal.
    adopted: bool,
}

impl Mailbox {
    pub(crate) fn reserve(router: Arc<dyn Router>) -> Result<Self> {
        let mut mailbox = Self::adopt(router, AgentId::new())?;
        mailbox.adopted = false;
        Ok(mailbox)
    }

    /// Reserve an inbox under an existing id. Fails if `id` is already registered.
    pub(crate) fn adopt(router: Arc<dyn Router>, id: AgentId) -> Result<Self> {
        let inbox = Inbox::new();
        router.register(id, Endpoint { shared: inbox.shared.clone() })?;
        Ok(Self { id, inbox: Some(inbox), router, adopted: true })
    }

    pub(crate) fn is_adopted(&self) -> bool {
        self.adopted
    }

    /// The id the spawned agent will take.
    pub fn id(&self) -> AgentId {
        self.id
    }

    /// The address of the reserved inbox.
    pub fn address(&self) -> Address {
        Address::new(self.id, self.router.clone())
    }

    pub(crate) fn into_parts(mut self) -> (AgentId, Inbox, Arc<dyn Router>) {
        let inbox = self.inbox.take().expect("a mailbox owns its inbox until split");
        (self.id, inbox, self.router.clone())
    }
}

impl Drop for Mailbox {
    fn drop(&mut self) {
        if let Some(inbox) = self.inbox.take() {
            self.router.unregister(self.id);
            inbox.shared.finish();
        }
    }
}

impl std::fmt::Debug for Mailbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mailbox").field("id", &self.id).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::Block;
    use crate::content::Text;
    use crate::router::LocalRouter;

    fn text(t: &str) -> Content {
        vec![Box::new(Text { text: t.into() }) as Box<dyn Block>]
    }

    fn reserve() -> (Arc<dyn Router>, Mailbox) {
        let router: Arc<dyn Router> = Arc::new(LocalRouter::new());
        let mailbox = Mailbox::reserve(router.clone()).unwrap();
        (router, mailbox)
    }

    #[tokio::test]
    async fn address_send_delivers_to_inbox() {
        let (_router, mailbox) = reserve();
        let addr = mailbox.address();
        let (_, inbox, _) = mailbox.into_parts();
        addr.send(Signal::Deliver(Delivery::new(None, text("hi"), None, None))).await.unwrap();
        match inbox.recv().await.unwrap() {
            Signal::Deliver(d) => assert_eq!(d.content().len(), 1),
            Signal::Interrupt => panic!("expected Deliver"),
        }
    }

    #[tokio::test]
    async fn dropping_unspawned_mailbox_unregisters_it() {
        let (router, mailbox) = reserve();
        let id = mailbox.id();
        drop(mailbox);
        let err = router.deliver(id, Signal::Interrupt).await.unwrap_err();
        assert!(matches!(err, Error::UnknownAgent(got) if got == id), "got: {err:?}");
    }

    #[tokio::test]
    async fn close_drains_queued_then_rejects() {
        let inbox = Inbox::new();
        inbox.shared.push(Signal::Interrupt).unwrap();
        inbox.shared.close();
        assert!(matches!(inbox.shared.push(Signal::Interrupt), Err(Error::Closed)));
        assert!(matches!(inbox.recv().await, Some(Signal::Interrupt)));
        assert!(inbox.recv().await.is_none());
        assert!(matches!(inbox.shared.wait_for_signal().await, Err(Error::Closed)));
    }

    #[tokio::test]
    async fn adopting_a_registered_id_fails() {
        let (router, mailbox) = reserve();
        let err = Mailbox::adopt(router.clone(), mailbox.id()).unwrap_err();
        assert!(matches!(err, Error::DuplicateAgent(got) if got == mailbox.id()), "got: {err:?}");
        let id = mailbox.id();
        drop(mailbox);
        assert_eq!(Mailbox::adopt(router, id).unwrap().id(), id);
    }

    #[tokio::test]
    async fn closing_keeps_pending_requests_and_finishing_fails_them() {
        let inbox = Inbox::new();
        let first = Uuid::now_v7();
        let mut pending = inbox.shared.expect_reply(first).unwrap();
        inbox.shared.close();
        let mut after_close = inbox.shared.expect_reply(Uuid::now_v7()).unwrap();
        inbox
            .shared
            .push(Signal::Deliver(Delivery::new(None, text("reply"), Some(first), None)))
            .unwrap();
        assert_eq!(pending.wait().await.unwrap().correlation(), Some(first));
        assert!(matches!(inbox.shared.push(Signal::Interrupt), Err(Error::Closed)));

        inbox.shared.finish();
        assert!(matches!(after_close.wait().await, Err(Error::Closed)));
        assert!(matches!(inbox.shared.expect_reply(Uuid::now_v7()), Err(Error::Closed)));
    }

    #[tokio::test]
    async fn correlated_reply_bypasses_queue() {
        let inbox = Inbox::new();
        let correlation = Uuid::now_v7();
        let mut pending = inbox.shared.expect_reply(correlation).unwrap();
        inbox
            .shared
            .push(Signal::Deliver(Delivery::new(None, text("reply"), Some(correlation), None)))
            .unwrap();
        let reply = pending.wait().await.unwrap();
        assert_eq!(reply.correlation(), Some(correlation));
        assert!(inbox.try_recv().is_none());
    }

    #[tokio::test]
    async fn late_reply_is_queued_after_request_is_withdrawn() {
        let inbox = Inbox::new();
        let correlation = Uuid::now_v7();
        drop(inbox.shared.expect_reply(correlation).unwrap());
        inbox
            .shared
            .push(Signal::Deliver(Delivery::new(None, text("late"), Some(correlation), None)))
            .unwrap();
        assert!(matches!(inbox.try_recv(), Some(Signal::Deliver(_))));
    }

    #[test]
    fn signal_round_trips_through_json() {
        let from = AgentId::new();
        let delivery = Delivery::new(Some(from), text("hi"), Some(Uuid::now_v7()), Some(from));
        let json = serde_json::to_string(&Signal::Deliver(delivery.clone())).unwrap();
        let Signal::Deliver(back) = serde_json::from_str(&json).unwrap() else {
            panic!("expected Deliver, got: {json}");
        };
        assert_eq!(back.from(), Some(from));
        assert_eq!(back.reply_to(), Some(from));
        assert_eq!(back.correlation(), delivery.correlation());
        assert_eq!(back.content().len(), 1);

        let json = serde_json::to_string(&Signal::Interrupt).unwrap();
        assert!(matches!(serde_json::from_str(&json).unwrap(), Signal::Interrupt));
    }
}
