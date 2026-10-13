//! Agent messaging: the [`Signal`]s agents exchange, the inbox each agent drains, and the handles
//! used to reach it.
//!
//! Every agent has an inbox registered with the runtime under its [`AgentId`]. Senders hold an
//! [`Address`], and the runtime hands each signal to the recipient's inbox. Code outside any agent
//! takes part through an [`Endpoint`].

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc::WeakUnboundedSender;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::content::Content;
use crate::content::clone_content;
use crate::content::render_text;
use crate::error::Error;
use crate::error::Result;
use crate::event::DeliveryDropped;
use crate::event::DropReason;
use crate::event::Event;
use crate::id::AgentId;
use crate::router::Router;

/// A message for an agent, built by [`Cx::send`](crate::Cx::send),
/// [`Cx::request`](crate::Cx::request), [`Cx::reply`](crate::Cx::reply), the same methods on
/// [`Endpoint`], or [`Harness::send`](crate::Harness::send).
#[derive(Debug)]
pub struct Delivery {
    from: Option<AgentId>,
    content: Content,
    correlation: Option<Uuid>,
    reply_to: Option<AgentId>,
    error: bool,
    withdrawn: Option<CancellationToken>,
}

impl Delivery {
    pub(crate) fn new(
        from: Option<AgentId>,
        content: Content,
        correlation: Option<Uuid>,
        reply_to: Option<AgentId>,
    ) -> Self {
        Self { from, content, correlation, reply_to, error: false, withdrawn: None }
    }

    /// The sending agent or [`Endpoint`]; `None` when sent with
    /// [`Harness::send`](crate::Harness::send).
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

    /// The content as text: [`render_text`](crate::render_text) of it.
    pub fn text(&self) -> String {
        render_text(&self.content)
    }

    /// Pairs a request with its reply.
    pub fn correlation(&self) -> Option<Uuid> {
        self.correlation
    }

    /// Who is waiting for a reply, if the sender asked for one. Answer with
    /// [`Cx::reply`](crate::Cx::reply) or [`Endpoint::reply`].
    pub fn reply_to(&self) -> Option<AgentId> {
        self.reply_to
    }

    /// Whether this is a request whose sender has stopped waiting for the reply: it has its
    /// reply, timed out, was cancelled, or finished. A policy can skip such a request. Always
    /// `false` for a delivery that is not a request.
    pub fn is_withdrawn(&self) -> bool {
        self.withdrawn.as_ref().is_some_and(CancellationToken::is_cancelled)
    }

    /// Completes once [`is_withdrawn`](Self::is_withdrawn) is true, so a policy can stop serving
    /// a request nobody waits for. Never completes for a delivery that is not a request.
    pub async fn withdrawn(&self) {
        match &self.withdrawn {
            Some(token) => token.cancelled().await,
            None => std::future::pending().await,
        }
    }

    /// A reply answers a request: it carries the request's correlation and asks for no reply.
    fn is_reply(&self) -> bool {
        self.correlation.is_some() && self.reply_to.is_none()
    }
}

impl Clone for Delivery {
    fn clone(&self) -> Self {
        Self {
            from: self.from,
            content: clone_content(&self.content),
            correlation: self.correlation,
            reply_to: self.reply_to,
            error: self.error,
            withdrawn: self.withdrawn.clone(),
        }
    }
}

/// What an agent's inbox receives.
#[derive(Clone, Debug)]
pub enum Signal {
    /// A message.
    Deliver(Delivery),
    /// A request to stop, interpreted by the agent's policy.
    Interrupt,
}

pub(crate) struct InboxShared {
    state: Mutex<InboxState>,
    notify: Notify,
    /// Cancelled when the inbox's owner stops, so requests it holds fail rather than wait.
    stopped: CancellationToken,
}

struct InboxState {
    queue: VecDeque<Signal>,
    /// Requests awaiting a reply, keyed by correlation. Correlations are UUIDv7s, so the map is
    /// in request order and `finish` fails pending requests in the order they were made.
    pending: BTreeMap<Uuid, oneshot::Sender<Delivery>>,
    /// No more signals are queued. Replies to pending requests are still handed over.
    closed: bool,
    /// The owner has stopped: nothing is accepted, and no request can await a reply.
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
            stopped: CancellationToken::new(),
        })
    }

    /// A reply completes the pending request it answers, even after [`close`](Self::close), and
    /// fails with [`Error::RequestWithdrawn`] when that request is no longer pending. Every other
    /// signal is queued.
    fn push(&self, signal: Signal) -> Result<()> {
        let mut state = self.state.lock();
        let signal = match signal {
            Signal::Deliver(d) if d.is_reply() => {
                let waiter = d.correlation.and_then(|c| state.pending.remove(&c));
                return match waiter {
                    Some(waiter) => waiter.send(d).map_err(|_| Error::RequestWithdrawn),
                    None => Err(Error::RequestWithdrawn),
                };
            }
            other => other,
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

    /// Close the inbox, fail every pending request, and fail requests waiting on this owner, for
    /// an owner that has stopped.
    pub(crate) fn finish(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.finished = true;
        state.pending.clear();
        state.queue.clear();
        drop(state);
        self.stopped.cancel();
        self.notify.notify_waiters();
    }

    /// Discard the queued signals, returning a [`DeliveryDropped`] for each delivery among them,
    /// as `agent`'s inbox.
    pub(crate) fn discard_queued(&self, agent: AgentId) -> Vec<DeliveryDropped> {
        let queued = std::mem::take(&mut self.state.lock().queue);
        queued
            .into_iter()
            .filter_map(|signal| match signal {
                Signal::Deliver(d) => Some(DeliveryDropped {
                    agent,
                    from: d.from,
                    correlation: d.correlation,
                    reason: DropReason::Finished,
                }),
                Signal::Interrupt => None,
            })
            .collect()
    }

    pub(crate) fn stopped(&self) -> CancellationToken {
        self.stopped.clone()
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
        Ok(PendingReply {
            inbox: self.clone(),
            correlation,
            rx,
            withdrawn: CancellationToken::new(),
        })
    }
}

/// A registered request awaiting its reply. Dropping it withdraws the request, so a late reply is
/// refused with [`Error::RequestWithdrawn`], and cancels `withdrawn`, which the request's delivery
/// carries to its recipient.
pub(crate) struct PendingReply {
    inbox: Arc<InboxShared>,
    correlation: Uuid,
    rx: oneshot::Receiver<Delivery>,
    withdrawn: CancellationToken,
}

impl PendingReply {
    pub(crate) async fn wait(&mut self) -> Result<Delivery> {
        (&mut self.rx).await.map_err(|_| Error::Closed)
    }
}

impl Drop for PendingReply {
    fn drop(&mut self) {
        self.inbox.state.lock().pending.remove(&self.correlation);
        self.withdrawn.cancel();
    }
}

/// Send `content` from `me` to `to` as a request and wait for its reply. `cancel`, when given,
/// abandons the wait with [`Error::Cancelled`]. A reply sent with `reply_error` fails with
/// [`Error::ErrorReply`].
pub(crate) async fn request(
    me: AgentId,
    inbox: &Arc<InboxShared>,
    to: &Address,
    content: Content,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<Delivery> {
    let correlation = Uuid::now_v7();
    let mut pending = inbox.expect_reply(correlation)?;
    let route = to.router.route(to.id)?;
    let stopped = route.shared.stopped();
    let delivery = Delivery {
        withdrawn: Some(pending.withdrawn.clone()),
        ..Delivery::new(Some(me), content, Some(correlation), Some(me))
    };
    route.push(Signal::Deliver(delivery)).map_err(|e| unreachable_as_unknown(e, to.id))?;
    let cancelled = async {
        match cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending().await,
        }
    };
    // A reply already handed over wins over everything else, so its sender is never told it
    // was received when it was not.
    tokio::select! {
        biased;
        reply = pending.wait() => match reply? {
            reply if reply.error => Err(Error::ErrorReply(reply.text())),
            reply => Ok(reply),
        },
        _ = cancelled => Err(Error::Cancelled),
        _ = stopped.cancelled() => Err(Error::NoReply(to.id)),
        _ = tokio::time::sleep(timeout) => Err(Error::TimedOut),
    }
}

/// Answer `to` with `content`, from `me`; with `error`, the requester's `request` fails with
/// [`Error::ErrorReply`] holding the content's text.
pub(crate) fn reply(
    router: &Router,
    me: AgentId,
    to: &Delivery,
    content: Content,
    error: bool,
) -> Result<()> {
    let requester = to.reply_to().ok_or(Error::NoReplyTo)?;
    let delivery = Delivery { error, ..Delivery::new(Some(me), content, to.correlation(), None) };
    match router.deliver(requester, Signal::Deliver(delivery)) {
        Err(Error::UnknownAgent(_)) => Err(Error::RequestWithdrawn),
        other => other,
    }
}

/// The receiving side of an inbox, owned by its agent's [`crate::Session`] or an [`Endpoint`].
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

/// The push side of an inbox. The router holds one per registered id.
#[derive(Clone)]
pub(crate) struct Route {
    shared: Arc<InboxShared>,
}

impl Route {
    /// Hand `signal` to the inbox. Fails with [`Error::Closed`] once the inbox is closed, unless
    /// `signal` is a reply.
    pub(crate) fn push(&self, signal: Signal) -> Result<()> {
        self.shared.push(signal)
    }
}

/// A sender sees a closed inbox the same as a missing one: nothing at `id` accepts signals.
pub(crate) fn unreachable_as_unknown(e: Error, id: AgentId) -> Error {
    match e {
        Error::Closed => Error::UnknownAgent(id),
        other => other,
    }
}

/// How to reach an agent or an [`Endpoint`].
#[derive(Clone)]
pub struct Address {
    id: AgentId,
    router: Arc<Router>,
}

impl Address {
    pub(crate) fn new(id: AgentId, router: Arc<Router>) -> Self {
        Self { id, router }
    }

    /// The id it reaches.
    pub fn id(&self) -> AgentId {
        self.id
    }

    /// Route `signal` to the inbox. [`Delivery`] has no public constructor, so this sends
    /// [`Signal::Interrupt`] or forwards an existing delivery unchanged. Use
    /// [`Cx::send`](crate::Cx::send), [`Endpoint::send`], or
    /// [`Harness::send`](crate::Harness::send) to send content.
    ///
    /// Fails with [`Error::UnknownAgent`] when nothing at this address accepts signals, and with
    /// [`Error::RequestWithdrawn`] for a reply nobody waits for.
    pub async fn send(&self, signal: Signal) -> Result<()> {
        self.router.deliver(self.id, signal)
    }
}

impl std::fmt::Debug for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Address").field("id", &self.id).finish()
    }
}

/// An inbox reserved ahead of a spawn, so peers can be given its [`Address`] before the agent
/// exists. Reserve one under a fresh id with [`Harness::mailbox`](crate::Harness::mailbox) or
/// [`Cx::mailbox`](crate::Cx::mailbox); the id is registered immediately, so signals sent before
/// the spawn are queued. Pass it to [`SpawnBuilder::inbox`](crate::SpawnBuilder::inbox) and the
/// spawned agent takes this id and the signals queued for it.
///
/// A spawn that fails before the agent takes the inbox, in spawn middleware or while the agent
/// is being validated, leaves it reserved, so the spawn can be retried. Once an agent has taken
/// it, spawning into it again fails with [`Error::InvalidSpawn`]. Dropping the mailbox before an
/// agent takes it closes it, unregisters the id, and fails requests sent to it with
/// [`Error::NoReply`], and reports each delivery still queued in it as a [`DeliveryDropped`];
/// after that, dropping it does nothing.
pub struct Mailbox {
    reservation: Arc<Reservation>,
}

/// A registered inbox, unregistered when the last [`Mailbox`] sharing it drops unless an agent
/// has taken it.
struct Reservation {
    id: AgentId,
    inbox: Inbox,
    router: Arc<Router>,
    taken: AtomicBool,
    /// Where deliveries discarded with an untaken reservation are reported, if anywhere. Weak, so
    /// a mailbox kept after its runtime is dropped does not keep the event bus running.
    events: Option<WeakUnboundedSender<Arc<dyn Event>>>,
}

impl Mailbox {
    pub(crate) fn reserve(
        router: Arc<Router>,
        events: Option<WeakUnboundedSender<Arc<dyn Event>>>,
    ) -> Self {
        Self::adopt(router, AgentId::new(), events).expect("a fresh agent id is never registered")
    }

    /// Reserve an inbox under an existing id. Fails if `id` is already registered.
    pub(crate) fn adopt(
        router: Arc<Router>,
        id: AgentId,
        events: Option<WeakUnboundedSender<Arc<dyn Event>>>,
    ) -> Result<Self> {
        let inbox = Inbox::new();
        router.register(id, Route { shared: inbox.shared.clone() })?;
        let taken = AtomicBool::new(false);
        let reservation = Reservation { id, inbox, router, taken, events };
        Ok(Self { reservation: Arc::new(reservation) })
    }

    /// The id the spawned agent will take.
    pub fn id(&self) -> AgentId {
        self.reservation.id
    }

    /// The address of the reserved inbox.
    pub fn address(&self) -> Address {
        Address::new(self.reservation.id, self.reservation.router.clone())
    }

    /// Another handle on the same reservation, which stays registered while either is alive.
    pub(crate) fn share(&self) -> Self {
        Self { reservation: self.reservation.clone() }
    }

    /// Take the inbox for an agent, which then owns the registration. Fails with
    /// [`Error::InvalidSpawn`] if an agent already took it.
    pub(crate) fn take(&self) -> Result<(AgentId, Inbox, Arc<Router>)> {
        let Reservation { id, inbox, router, taken, .. } = &*self.reservation;
        if taken.swap(true, Ordering::SeqCst) {
            return Err(Error::InvalidSpawn(format!("mailbox {id} already belongs to an agent")));
        }
        Ok((*id, Inbox { shared: inbox.shared.clone() }, router.clone()))
    }

    fn inbox(&self) -> &Inbox {
        &self.reservation.inbox
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !*self.taken.get_mut() {
            self.router.unregister(self.id);
            let dropped = self.inbox.shared.discard_queued(self.id);
            self.inbox.shared.finish();
            if let Some(events) = self.events.as_ref().and_then(WeakUnboundedSender::upgrade) {
                for event in dropped {
                    let _ = events.send(Arc::new(event));
                }
            }
        }
    }
}

impl std::fmt::Debug for Mailbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mailbox").field("id", &self.id()).finish()
    }
}

/// A registered inbox with no agent behind it, for code outside any agent (such as `main`) to
/// exchange messages with agents: receive deliveries, send, make requests, and reply. Create one
/// with [`Harness::endpoint`](crate::Harness::endpoint). It is not an agent: nothing journals its
/// messages, and it has no lineage, middleware, or cancellation.
///
/// Dropping it unregisters its id. Requests agents made to it then fail with [`Error::NoReply`],
/// and replies to its own requests are refused.
pub struct Endpoint {
    mailbox: Mailbox,
}

impl Endpoint {
    pub(crate) fn new(router: Arc<Router>) -> Self {
        Self { mailbox: Mailbox::reserve(router, None) }
    }

    fn inbox(&self) -> &Inbox {
        self.mailbox.inbox()
    }

    pub(crate) fn shared(&self) -> &Arc<InboxShared> {
        self.inbox().shared()
    }

    /// Its id, which [`Delivery::from`] reports for what it sends.
    pub fn id(&self) -> AgentId {
        self.mailbox.id()
    }

    /// Its address, for agents to send to.
    pub fn address(&self) -> Address {
        self.mailbox.address()
    }

    /// The next signal sent to it, waiting for one. Nothing ends the wait but a signal, shutdown
    /// included; bound it with a timeout or select if needed.
    pub async fn recv(&self) -> Signal {
        self.inbox().recv().await.expect("an endpoint's inbox closes only when it drops")
    }

    /// The next queued signal, without waiting.
    pub fn try_recv(&self) -> Option<Signal> {
        self.inbox().try_recv()
    }

    /// Send `content` to `to`.
    pub async fn send(&self, to: &Address, content: Content) -> Result<()> {
        to.send(Signal::Deliver(Delivery::new(Some(self.id()), content, None, None))).await
    }

    /// Send `content` to `to` and wait up to `timeout` for the recipient to answer with
    /// [`Cx::reply`](crate::Cx::reply). Pass [`Duration::MAX`] to wait as long as the recipient
    /// runs. The reply is handed straight to this call and never enters this endpoint's inbox.
    ///
    /// Fails with [`Error::NoReply`] if the recipient stops without replying,
    /// [`Error::ErrorReply`] if it answers with [`reply_error`](crate::Cx::reply_error), and
    /// [`Error::TimedOut`] once `timeout` expires. A reply that arrives after a failure is refused.
    pub async fn request(
        &self,
        to: &Address,
        content: Content,
        timeout: Duration,
    ) -> Result<Delivery> {
        request(self.id(), self.shared(), to, content, timeout, None).await
    }

    /// Answer `to` with `content`. Fails with [`Error::NoReplyTo`] if its sender did not ask for a
    /// reply and [`Error::RequestWithdrawn`] if the sender stopped waiting.
    pub async fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        reply(&self.mailbox.reservation.router, self.id(), to, content, false)
    }

    /// Answer `to` with an error: the requester's `request` fails with [`Error::ErrorReply`]
    /// holding `message`. Fails as [`reply`](Self::reply) does.
    pub async fn reply_error(&self, to: &Delivery, message: impl Into<String>) -> Result<()> {
        let router = &self.mailbox.reservation.router;
        reply(router, self.id(), to, crate::content::text_content(message), true)
    }
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint").field("id", &self.id()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::Block;
    use crate::content::Text;

    fn text(t: &str) -> Content {
        vec![Box::new(Text { text: t.into() }) as Box<dyn Block>]
    }

    fn reserve() -> (Arc<Router>, Mailbox) {
        let router = Arc::new(Router::default());
        let mailbox = Mailbox::reserve(router.clone(), None);
        (router, mailbox)
    }

    #[tokio::test]
    async fn address_send_delivers_to_inbox() {
        let (_router, mailbox) = reserve();
        let addr = mailbox.address();
        let (_, inbox, _) = mailbox.take().unwrap();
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
        let err = router.deliver(id, Signal::Interrupt).unwrap_err();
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
        let err = Mailbox::adopt(router.clone(), mailbox.id(), None).unwrap_err();
        assert!(matches!(err, Error::DuplicateAgent(got) if got == mailbox.id()), "got: {err:?}");
        let id = mailbox.id();
        drop(mailbox);
        assert_eq!(Mailbox::adopt(router, id, None).unwrap().id(), id);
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
    async fn late_reply_is_refused_after_request_is_withdrawn() {
        let inbox = Inbox::new();
        let correlation = Uuid::now_v7();
        drop(inbox.shared.expect_reply(correlation).unwrap());
        let late = Delivery::new(None, text("late"), Some(correlation), None);
        assert!(matches!(inbox.shared.push(Signal::Deliver(late)), Err(Error::RequestWithdrawn)));
        assert!(inbox.try_recv().is_none());
    }

    #[tokio::test]
    async fn a_request_to_a_mailbox_dropped_unanswered_fails_with_no_reply() {
        let router = Arc::new(Router::default());
        let me = Endpoint::new(router.clone());
        let mailbox = Mailbox::reserve(router, None);
        let to = mailbox.address();
        let request = me.request(&to, text("q"), Duration::MAX);
        let drop_mailbox = async move {
            tokio::task::yield_now().await;
            drop(mailbox);
        };
        let (result, ()) = tokio::join!(request, drop_mailbox);
        assert!(matches!(result, Err(Error::NoReply(id)) if id == to.id()), "got: {result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_times_out_and_its_late_reply_is_refused() {
        let router = Arc::new(Router::default());
        let (asker, answerer) = (Endpoint::new(router.clone()), Endpoint::new(router));
        let result = asker.request(&answerer.address(), text("q"), Duration::from_secs(5)).await;
        assert!(matches!(result, Err(Error::TimedOut)), "got: {result:?}");
        let Signal::Deliver(request) = answerer.recv().await else { panic!("expected a request") };
        let late = answerer.reply(&request, text("a")).await;
        assert!(matches!(late, Err(Error::RequestWithdrawn)), "got: {late:?}");
    }

    #[tokio::test]
    async fn endpoints_request_and_reply() {
        let router = Arc::new(Router::default());
        let (asker, answerer) = (Endpoint::new(router.clone()), Endpoint::new(router));
        let to = answerer.address();
        let ask = asker.request(&to, text("ping"), Duration::MAX);
        let answer = async {
            let Signal::Deliver(request) = answerer.recv().await else {
                panic!("expected a request")
            };
            assert_eq!(request.from(), Some(asker.id()));
            answerer.reply(&request, text("pong")).await.unwrap();
        };
        let (reply, ()) = tokio::join!(ask, answer);
        assert_eq!(reply.unwrap().text(), "pong");
        assert!(asker.try_recv().is_none(), "a reply never enters the inbox");
    }

    #[tokio::test]
    async fn a_closed_inbox_is_unknown_to_senders() {
        let (router, mailbox) = reserve();
        mailbox.inbox().shared.close();
        let err = router.deliver(mailbox.id(), Signal::Interrupt).unwrap_err();
        assert!(matches!(err, Error::UnknownAgent(id) if id == mailbox.id()), "got: {err:?}");
    }
}
