//! Agent messaging: the [`Delivery`]s agents exchange, the inbox each agent drains, and the
//! handles used to reach it.
//!
//! Every agent has an inbox registered with the runtime under its [`AgentId`]. Senders name the
//! recipient by id, and the runtime hands each delivery to the recipient's inbox. Code outside any
//! agent takes part through an [`Endpoint`].

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::Notify;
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
use crate::id::AgentId;
use crate::router::Owner;
use crate::router::Router;
use crate::subscription::EventBus;

/// Content sent to an agent's inbox, built by [`Cx::send`](crate::Cx::send),
/// [`Cx::request`](crate::Cx::request), [`Cx::reply`](crate::Cx::reply), or the same methods on
/// [`Endpoint`].
#[derive(Debug)]
pub struct Delivery {
    from: AgentId,
    content: Content,
    correlation: Option<Uuid>,
    request: bool,
    error: Option<Error>,
    withdrawn: Option<CancellationToken>,
}

impl Delivery {
    pub(crate) fn new(
        from: AgentId,
        content: Content,
        correlation: Option<Uuid>,
        request: bool,
    ) -> Self {
        Self { from, content, correlation, request, error: None, withdrawn: None }
    }

    /// The sending agent or [`Endpoint`].
    pub fn from(&self) -> AgentId {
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
    pub(crate) fn correlation(&self) -> Option<Uuid> {
        self.correlation
    }

    /// Whether the sender asked for a reply. Answer a request with
    /// [`Cx::reply`](crate::Cx::reply) or [`Endpoint::reply`].
    pub fn is_request(&self) -> bool {
        self.request
    }

    /// Whether this is a request whose sender has stopped waiting for the reply: it has its
    /// reply, timed out, was cancelled, or finished. A policy can skip such a request. Always
    /// `false` for a delivery that is not a request.
    pub fn is_withdrawn(&self) -> bool {
        self.withdrawn.as_ref().is_some_and(CancellationToken::is_cancelled)
    }

    /// A reply answers a request: it carries the request's correlation and asks for no reply.
    fn is_reply(&self) -> bool {
        self.correlation.is_some() && !self.request
    }
}

impl Clone for Delivery {
    fn clone(&self) -> Self {
        Self {
            from: self.from,
            content: clone_content(&self.content),
            correlation: self.correlation,
            request: self.request,
            error: self.error.clone(),
            withdrawn: self.withdrawn.clone(),
        }
    }
}

pub(crate) struct InboxShared {
    state: Mutex<InboxState>,
    notify: Notify,
    /// Cancelled when the inbox's owner stops, so requests it holds fail rather than wait.
    stopped: CancellationToken,
}

struct InboxState {
    queue: VecDeque<Delivery>,
    /// Requests awaiting a reply, keyed by correlation. Correlations are UUIDv7s, so the map is
    /// in request order and `finish` fails pending requests in the order they were made.
    pending: BTreeMap<Uuid, oneshot::Sender<Delivery>>,
    /// No more deliveries are queued. Replies to pending requests are still handed over.
    closed: bool,
    /// The owner has stopped: nothing is accepted, and no request can await a reply.
    finished: bool,
}

impl InboxShared {
    pub(crate) fn new() -> Arc<Self> {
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
    /// delivery is queued.
    fn push(&self, delivery: Delivery) -> Result<()> {
        let mut state = self.state.lock();
        if delivery.is_reply() {
            let waiter = delivery.correlation.and_then(|c| state.pending.remove(&c));
            return match waiter {
                Some(waiter) => waiter.send(delivery).map_err(|_| Error::RequestWithdrawn),
                None => Err(Error::RequestWithdrawn),
            };
        }
        if state.closed {
            return Err(Error::Closed);
        }
        state.queue.push_back(delivery);
        drop(state);
        self.notify.notify_waiters();
        Ok(())
    }

    /// Stop queueing deliveries. Queued deliveries are still received, and pending requests still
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

    /// Close the inbox and discard the queued deliveries, returning a [`DeliveryDropped`] for
    /// each, as `agent`'s inbox. A send racing this either is among those reported or fails.
    pub(crate) fn discard_queued(&self, agent: AgentId) -> Vec<DeliveryDropped> {
        let queued = {
            let mut state = self.state.lock();
            state.closed = true;
            std::mem::take(&mut state.queue)
        };
        queued
            .into_iter()
            .map(|d| DeliveryDropped {
                agent,
                from: d.from,
                correlation: d.correlation,
                reason: DropReason::Finished,
            })
            .collect()
    }

    pub(crate) fn stopped(&self) -> CancellationToken {
        self.stopped.clone()
    }

    async fn recv(&self) -> Result<Delivery> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(delivery) = self.try_recv()? {
                return Ok(delivery);
            }
            notified.await;
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    fn try_recv(&self) -> Result<Option<Delivery>> {
        let mut state = self.state.lock();
        match state.queue.pop_front() {
            Some(delivery) => Ok(Some(delivery)),
            None if state.closed => Err(Error::Closed),
            None => Ok(None),
        }
    }

    pub(crate) async fn wait_for_delivery(&self) -> Result<()> {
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

/// Who makes a request.
pub(crate) enum Requester<'a> {
    /// An agent, whose cancel abandons the wait with [`Error::Cancelled`], and whose wait the
    /// router tracks if `blocks`.
    Agent { id: AgentId, cancel: &'a CancellationToken, blocks: bool },
    /// An endpoint.
    Endpoint(AgentId),
}

/// Send `content` from `me` to `to` as a request and wait for its reply. A reply sent with
/// `reply_error` fails with [`Error::ErrorReply`].
pub(crate) async fn request(
    requester: Requester<'_>,
    inbox: &Arc<InboxShared>,
    router: &Router,
    to: AgentId,
    content: Content,
    timeout: Duration,
) -> Result<Delivery> {
    let (me, cancel, blocks) = match requester {
        Requester::Agent { id, cancel, blocks } => (id, Some(cancel), blocks),
        Requester::Endpoint(id) => (id, None, false),
    };
    let correlation = Uuid::now_v7();
    let mut pending = inbox.expect_reply(correlation)?;
    let route = router.route(to)?;
    let _wait = match blocks {
        true => Some(router.wait(me, to)?),
        false => None,
    };
    let stopped = route.shared.stopped();
    let delivery = Delivery {
        withdrawn: Some(pending.withdrawn.clone()),
        ..Delivery::new(me, content, Some(correlation), true)
    };
    route.push(delivery).map_err(|e| closed_as_unreachable(e, to))?;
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
            Delivery { error: Some(error), .. } => Err(Error::ErrorReply(Arc::new(error))),
            reply => Ok(reply),
        },
        _ = cancelled => Err(Error::Cancelled),
        _ = stopped.cancelled() => Err(Error::NoReply(to)),
        _ = tokio::time::sleep(timeout) => Err(Error::TimedOut),
    }
}

/// Answer `to` from `me`: the requester's `request` returns the content, or fails with
/// [`Error::ErrorReply`] holding the error.
pub(crate) fn reply(
    router: &Router,
    me: AgentId,
    to: &Delivery,
    answer: Result<Content, Error>,
) -> Result<()> {
    if !to.is_request() {
        return Err(Error::NotARequest);
    }
    let requester = to.from();
    let (content, error) = match answer {
        Ok(content) => (content, None),
        Err(error) => (Content::new(), Some(error)),
    };
    let delivery = Delivery { error, ..Delivery::new(me, content, to.correlation(), false) };
    match router.deliver(requester, delivery) {
        Err(Error::Unreachable(_)) => Err(Error::RequestWithdrawn),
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

    /// The next delivery, waiting for one. Fails with [`Error::Closed`] once the inbox is closed
    /// and drained.
    pub(crate) async fn recv(&self) -> Result<Delivery> {
        self.shared.recv().await
    }

    /// The next queued delivery, or `None` if nothing is queued. Fails with [`Error::Closed`]
    /// once the inbox is closed and drained.
    pub(crate) fn try_recv(&self) -> Result<Option<Delivery>> {
        self.shared.try_recv()
    }

    /// Whether the inbox is closed: it queues no more deliveries.
    pub(crate) fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }
}

/// The push side of an inbox. The router holds one per registered id.
#[derive(Clone)]
pub(crate) struct Route {
    shared: Arc<InboxShared>,
}

impl Route {
    /// Hand `delivery` to the inbox. Fails with [`Error::Closed`] once the inbox is closed,
    /// unless `delivery` is a reply.
    pub(crate) fn push(&self, delivery: Delivery) -> Result<()> {
        self.shared.push(delivery)
    }

    pub(crate) fn close(&self) {
        self.shared.close();
    }
}

/// A sender sees a closed inbox the same as a missing one: nothing at `id` accepts deliveries.
pub(crate) fn closed_as_unreachable(e: Error, id: AgentId) -> Error {
    match e {
        Error::Closed => Error::Unreachable(id),
        other => other,
    }
}

/// An inbox reserved ahead of a spawn, so peers can be given its id before the agent exists.
/// Reserve one under a fresh id with [`Harness::reserve_inbox`](crate::Harness::reserve_inbox) or
/// [`Cx::reserve_inbox`](crate::Cx::reserve_inbox), or under a chosen id with
/// [`Harness::reserve_inbox_at`](crate::Harness::reserve_inbox_at) or
/// [`Cx::reserve_inbox_at`](crate::Cx::reserve_inbox_at); the id is registered immediately, so
/// deliveries sent before the spawn are queued. Pass it to
/// [`SpawnBuilder::inbox`](crate::SpawnBuilder::inbox) and the spawned agent takes this id and the
/// deliveries queued for it.
///
/// A spawn that fails before the agent takes the inbox, in spawn middleware or while the agent
/// is being validated, leaves it reserved, so the spawn can be retried. A spawn that fails while
/// journaling the agent's spawn, as when the journal refuses it with
/// [`Error::AlreadyJournaled`], consumes it. Once an agent has taken it, spawning into it again
/// fails with [`Error::InvalidSpawn`]. Dropping the reservation before an
/// agent takes it closes it, unregisters the id, and fails requests sent to it with
/// [`Error::NoReply`], and reports each delivery still queued in it as a [`DeliveryDropped`];
/// after that, dropping it does nothing.
pub struct InboxReservation {
    reservation: Arc<Reservation>,
}

/// A registered inbox, unregistered when the last [`InboxReservation`] sharing it drops unless an
/// agent has taken it.
struct Reservation {
    id: AgentId,
    inbox: Inbox,
    router: Arc<Router>,
    taken: AtomicBool,
    /// Where deliveries discarded with an untaken reservation are reported, if anywhere. Weak, so
    /// a reservation kept after its runtime is dropped does not keep subscriptions open.
    events: Option<Weak<EventBus>>,
}

impl InboxReservation {
    pub(crate) fn reserve(router: Arc<Router>, events: Option<Weak<EventBus>>) -> Self {
        Self::adopt(router, AgentId::new(), events).expect("a fresh agent id is never registered")
    }

    /// Reserve an inbox under an existing id. Fails if `id` is already registered.
    pub(crate) fn adopt(
        router: Arc<Router>,
        id: AgentId,
        events: Option<Weak<EventBus>>,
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

    /// Another handle on the same reservation, which stays registered while either is alive.
    pub(crate) fn share(&self) -> Self {
        Self { reservation: self.reservation.clone() }
    }

    /// Take the inbox for an agent, which then owns the registration. Fails with
    /// [`Error::InvalidSpawn`] if an agent already took it.
    pub(crate) fn take(&self) -> Result<(AgentId, Inbox, Arc<Router>)> {
        let Reservation { id, inbox, router, taken, .. } = &*self.reservation;
        if taken.swap(true, Ordering::SeqCst) {
            return Err(Error::InvalidSpawn(format!(
                "reserved inbox {id} already belongs to an agent"
            )));
        }
        Ok((*id, Inbox { shared: inbox.shared.clone() }, router.clone()))
    }

    fn inbox(&self) -> &Inbox {
        &self.reservation.inbox
    }

    fn router(&self) -> &Arc<Router> {
        &self.reservation.router
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !*self.taken.get_mut() {
            self.router.unregister(self.id);
            let dropped = self.inbox.shared.discard_queued(self.id);
            self.inbox.shared.finish();
            if let Some(events) = self.events.as_ref().and_then(Weak::upgrade) {
                for event in dropped {
                    events.emit(Arc::new(event.into()));
                }
            }
        }
    }
}

impl std::fmt::Debug for InboxReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboxReservation").field("id", &self.id()).finish()
    }
}

/// A registered inbox with no agent behind it, for code outside any agent (such as `main`) to
/// exchange deliveries with agents: receive them, send, make requests, reply, close inboxes,
/// cancel agents, and interrupt them. Create one with
/// [`Harness::endpoint`](crate::Harness::endpoint). It is not an agent: nothing journals its
/// deliveries, it has no lineage or middleware, and nothing can cancel it.
///
/// Only [`recv`](Self::recv) and [`request`](Self::request) wait; inboxes are unbounded, so
/// sending, replying, and closing return at once, as cancelling and interrupting do.
///
/// Dropping it unregisters its id. Requests agents made to it then fail with [`Error::NoReply`],
/// and replies to its own requests are refused.
pub struct Endpoint {
    reservation: InboxReservation,
}

impl Endpoint {
    pub(crate) fn new(router: Arc<Router>) -> Self {
        let reservation = InboxReservation::reserve(router, None);
        reservation.router().set_owner(reservation.id(), Owner::Endpoint);
        Self { reservation }
    }

    fn inbox(&self) -> &Inbox {
        self.reservation.inbox()
    }

    pub(crate) fn shared(&self) -> &Arc<InboxShared> {
        self.inbox().shared()
    }

    /// Its id, which [`Delivery::from`] reports for what it sends.
    pub fn id(&self) -> AgentId {
        self.reservation.id()
    }

    /// The next delivery sent to it, waiting for one. Fails with [`Error::Closed`] once its inbox
    /// is closed and drained, as [`Harness::shutdown`](crate::Harness::shutdown) leaves it.
    pub async fn recv(&self) -> Result<Delivery> {
        self.inbox().recv().await
    }

    /// The next queued delivery, or `None` if nothing is queued. Fails with [`Error::Closed`]
    /// once its inbox is closed and drained.
    pub fn try_recv(&self) -> Result<Option<Delivery>> {
        self.inbox().try_recv()
    }

    /// Send `content` to agent or endpoint `to`. Fails with [`Error::Unreachable`] when nothing
    /// at `to` accepts deliveries.
    pub fn send(&self, to: AgentId, content: Content) -> Result<()> {
        let delivery = Delivery::new(self.id(), content, None, false);
        self.reservation.router().deliver(to, delivery)
    }

    /// Close the inbox of agent or endpoint `to`, so it takes no more input: what is queued there
    /// is still received, then receiving fails with [`Error::Closed`], and later sends to `to`
    /// fail. What an agent does then is up to its policy;
    /// [`AgentHandle::cancel`](crate::AgentHandle::cancel) stops it at once. Closing an inbox that
    /// is already closed succeeds. Fails with [`Error::Unreachable`] when nothing is registered
    /// at `to`.
    pub fn close_inbox(&self, to: AgentId) -> Result<()> {
        self.reservation.router().close(to)
    }

    /// Cancel agent `to` and its descendants, as
    /// [`AgentHandle::cancel`](crate::AgentHandle::cancel) does. Fails with
    /// [`Error::Unreachable`] when no agent is running at `to`.
    pub fn cancel(&self, to: AgentId) -> Result<()> {
        self.reservation.router().cancel(to)
    }

    /// Interrupt the work agent `to` has in progress, without ending the agent, as
    /// [`AgentHandle::interrupt`](crate::AgentHandle::interrupt) does with `note`. Fails with
    /// [`Error::Unreachable`] when no agent is running at `to`.
    pub fn interrupt(&self, to: AgentId, note: Option<Content>) -> Result<()> {
        self.reservation.router().interrupt(to, note)
    }

    /// Send `content` to `to` and wait up to `timeout` for the recipient to answer with
    /// [`Cx::reply`](crate::Cx::reply). Pass [`Duration::MAX`] to wait as long as the recipient
    /// runs. The request is queued when the returned future is first polled. The reply is handed
    /// straight to this call and never enters this endpoint's inbox.
    ///
    /// Fails with [`Error::NoReply`] if the recipient stops without replying,
    /// [`Error::ErrorReply`] if it answers with [`reply_error`](crate::Cx::reply_error), and
    /// [`Error::TimedOut`] once `timeout` expires. A reply that arrives after a failure is refused.
    pub async fn request(
        &self,
        to: AgentId,
        content: Content,
        timeout: Duration,
    ) -> Result<Delivery> {
        let me = Requester::Endpoint(self.id());
        request(me, self.shared(), self.reservation.router(), to, content, timeout).await
    }

    /// Answer `to` with `content`. Fails with [`Error::NotARequest`] if its sender did not ask for
    /// a reply and [`Error::RequestWithdrawn`] if the sender stopped waiting.
    pub fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        reply(self.reservation.router(), self.id(), to, Ok(content))
    }

    /// Answer `to` with `error`: the requester's `request` fails with [`Error::ErrorReply`]
    /// holding it. Fails as [`reply`](Self::reply) does.
    pub fn reply_error(&self, to: &Delivery, error: Error) -> Result<()> {
        reply(self.reservation.router(), self.id(), to, Err(error))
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

    fn delivery(t: &str) -> Delivery {
        Delivery::new(AgentId::new(), text(t), None, false)
    }

    fn reserve() -> (Arc<Router>, InboxReservation) {
        let router = Arc::new(Router::default());
        let reservation = InboxReservation::reserve(router.clone(), None);
        (router, reservation)
    }

    #[tokio::test]
    async fn sending_by_id_delivers_to_inbox() {
        let (router, reservation) = reserve();
        let sender = Endpoint::new(router);
        let (id, inbox, _) = reservation.take().unwrap();
        sender.send(id, text("hi")).unwrap();
        assert_eq!(inbox.recv().await.unwrap().content().len(), 1);
    }

    #[tokio::test]
    async fn dropping_an_unspawned_reservation_unregisters_its_inbox() {
        let (router, reservation) = reserve();
        let id = reservation.id();
        drop(reservation);
        let err = router.deliver(id, delivery("hi")).unwrap_err();
        assert!(matches!(err, Error::Unreachable(got) if got == id), "got: {err:?}");
        let err = router.close(id).unwrap_err();
        assert!(matches!(err, Error::Unreachable(got) if got == id), "got: {err:?}");
    }

    #[tokio::test]
    async fn close_drains_queued_then_rejects() {
        let inbox = Inbox::new();
        assert!(matches!(inbox.try_recv(), Ok(None)));
        inbox.shared.push(delivery("first")).unwrap();
        inbox.shared.push(delivery("second")).unwrap();
        inbox.shared.close();
        assert!(matches!(inbox.shared.push(delivery("late")), Err(Error::Closed)));
        assert!(inbox.shared.wait_for_delivery().await.is_ok());
        assert_eq!(inbox.recv().await.unwrap().text(), "first");
        assert_eq!(inbox.try_recv().unwrap().unwrap().text(), "second");
        assert!(matches!(inbox.recv().await, Err(Error::Closed)));
        assert!(matches!(inbox.try_recv(), Err(Error::Closed)));
        assert!(matches!(inbox.shared.wait_for_delivery().await, Err(Error::Closed)));
    }

    #[test]
    fn an_inbox_reads_as_closed_once_closed_with_deliveries_still_queued() {
        let inbox = Inbox::new();
        inbox.shared.push(delivery("queued")).unwrap();
        assert!(!inbox.is_closed());
        inbox.shared.close();
        assert!(inbox.is_closed());
        assert_eq!(inbox.try_recv().unwrap().unwrap().text(), "queued");
    }

    #[tokio::test]
    async fn discarding_closes_so_no_later_send_is_lost() {
        let inbox = Inbox::new();
        inbox.shared.push(delivery("queued")).unwrap();
        let agent = AgentId::new();
        let dropped = inbox.shared.discard_queued(agent);
        assert_eq!(dropped.len(), 1);
        assert!(matches!(inbox.shared.push(delivery("late")), Err(Error::Closed)));
        assert!(inbox.shared.discard_queued(agent).is_empty());
    }

    #[tokio::test]
    async fn adopting_a_registered_id_fails() {
        let (router, reservation) = reserve();
        let err = InboxReservation::adopt(router.clone(), reservation.id(), None).unwrap_err();
        assert!(
            matches!(err, Error::DuplicateAgent(got) if got == reservation.id()),
            "got: {err:?}"
        );
        let id = reservation.id();
        drop(reservation);
        assert_eq!(InboxReservation::adopt(router, id, None).unwrap().id(), id);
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
            .push(Delivery::new(AgentId::new(), text("reply"), Some(first), false))
            .unwrap();
        assert_eq!(pending.wait().await.unwrap().correlation(), Some(first));
        assert!(matches!(inbox.shared.push(delivery("late")), Err(Error::Closed)));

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
            .push(Delivery::new(AgentId::new(), text("reply"), Some(correlation), false))
            .unwrap();
        let reply = pending.wait().await.unwrap();
        assert_eq!(reply.correlation(), Some(correlation));
        assert!(matches!(inbox.try_recv(), Ok(None)));
    }

    #[tokio::test]
    async fn late_reply_is_refused_after_request_is_withdrawn() {
        let inbox = Inbox::new();
        let correlation = Uuid::now_v7();
        drop(inbox.shared.expect_reply(correlation).unwrap());
        let late = Delivery::new(AgentId::new(), text("late"), Some(correlation), false);
        assert!(matches!(inbox.shared.push(late), Err(Error::RequestWithdrawn)));
        assert!(matches!(inbox.try_recv(), Ok(None)));
    }

    #[tokio::test]
    async fn a_request_to_an_inbox_dropped_unanswered_fails_with_no_reply() {
        let router = Arc::new(Router::default());
        let me = Endpoint::new(router.clone());
        let reservation = InboxReservation::reserve(router, None);
        let to = reservation.id();
        let request = me.request(to, text("q"), Duration::MAX);
        let drop_inbox = async move {
            tokio::task::yield_now().await;
            drop(reservation);
        };
        let (result, ()) = tokio::join!(request, drop_inbox);
        assert!(matches!(result, Err(Error::NoReply(id)) if id == to), "got: {result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_times_out_and_its_late_reply_is_refused() {
        let router = Arc::new(Router::default());
        let (asker, answerer) = (Endpoint::new(router.clone()), Endpoint::new(router));
        let result = asker.request(answerer.id(), text("q"), Duration::from_secs(5)).await;
        assert!(matches!(result, Err(Error::TimedOut)), "got: {result:?}");
        let request = answerer.recv().await.unwrap();
        let late = answerer.reply(&request, text("a"));
        assert!(matches!(late, Err(Error::RequestWithdrawn)), "got: {late:?}");
    }

    #[tokio::test]
    async fn endpoints_request_and_reply() {
        let router = Arc::new(Router::default());
        let (asker, answerer) = (Endpoint::new(router.clone()), Endpoint::new(router));
        let ask = asker.request(answerer.id(), text("ping"), Duration::MAX);
        let answer = async {
            let request = answerer.recv().await.unwrap();
            assert_eq!(request.from(), asker.id());
            answerer.reply(&request, text("pong")).unwrap();
        };
        let (reply, ()) = tokio::join!(ask, answer);
        assert_eq!(reply.unwrap().text(), "pong");
        assert!(matches!(asker.try_recv(), Ok(None)), "a reply never enters the inbox");
    }

    #[tokio::test]
    async fn a_closed_inbox_is_unknown_to_senders() {
        let (router, reservation) = reserve();
        reservation.inbox().shared.close();
        let err = router.deliver(reservation.id(), delivery("hi")).unwrap_err();
        assert!(matches!(err, Error::Unreachable(id) if id == reservation.id()), "got: {err:?}");
    }

    #[tokio::test]
    async fn an_endpoint_closed_by_id_drains_then_fails() {
        let router = Arc::new(Router::default());
        let (closer, closed) = (Endpoint::new(router.clone()), Endpoint::new(router));
        closer.send(closed.id(), text("queued")).unwrap();
        closer.close_inbox(closed.id()).unwrap();
        closer.close_inbox(closed.id()).unwrap();
        let err = closer.send(closed.id(), text("late")).unwrap_err();
        assert!(matches!(err, Error::Unreachable(id) if id == closed.id()), "got: {err:?}");
        assert_eq!(closed.recv().await.unwrap().text(), "queued");
        assert!(matches!(closed.recv().await, Err(Error::Closed)));
        assert!(matches!(closed.try_recv(), Err(Error::Closed)));
    }
}
