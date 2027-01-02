//! Agent messaging: the [`Delivery`]s agents exchange, and the handles used to reach an inbox.
//!
//! Every agent has an inbox registered with the runtime under its [`AgentId`]. Senders name the
//! recipient by id, and the runtime hands each delivery to the recipient's inbox. Code outside any
//! agent takes part through an [`Endpoint`].

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

use crate::after::After;
use crate::ask::Ask;
use crate::ask::Question;
use crate::ask::Requester;
use crate::ask::reply;
use crate::ask::request;
use crate::content::Content;
use crate::content::render_text;
use crate::depth::checked_content;
use crate::driver::Driver;
use crate::error::Error;
use crate::error::Result;
use crate::harness::RuntimeShared;
use crate::id::AgentId;
use crate::interrupt::Interrupting;
use crate::router::Route;
use crate::router::Router;
use crate::watched::Signal;
use crate::watched::Watched;

/// Names a delivery that an inbox accepted. No two deliveries share one, also across restarts, so
/// it can be journaled in a [`CustomEvent`](crate::event::CustomEvent). Sending gives it to the
/// sender, and [`Delivery::id`] to the recipient.
/// [`Cx::interrupt_delivery`](crate::Cx::interrupt_delivery) takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeliveryId {
    /// The inbox, which lives as long as one run of its agent.
    inbox: Uuid,
    /// Its place among those the inbox accepted, from 1.
    number: u64,
}

impl DeliveryId {
    /// What a delivery that no inbox accepted has.
    const NONE: Self = Self { inbox: Uuid::nil(), number: 0 };

    pub(crate) fn new(inbox: Uuid, number: u64) -> Self {
        Self { inbox, number }
    }

    /// Its number in `inbox`, or 0, which names none, if another accepted it.
    pub(crate) fn number_in(self, inbox: Uuid) -> u64 {
        if self.inbox == inbox { self.number } else { 0 }
    }
}

/// Content sent to an agent's inbox, built by [`Cx::send`](crate::Cx::send),
/// [`Cx::request`](crate::Cx::request), [`Cx::reply`](crate::Cx::reply), or the same methods on
/// [`Endpoint`].
#[derive(Clone, Debug)]
pub struct Delivery {
    id: DeliveryId,
    from: AgentId,
    content: Content,
    /// Pairs a request with its reply.
    correlation: Option<Uuid>,
    /// The request that waits for an answer to this.
    ask: Option<Arc<Question>>,
}

impl Delivery {
    pub(crate) fn new(from: AgentId, content: Content) -> Self {
        Self { id: DeliveryId::NONE, from, content, correlation: None, ask: None }
    }

    /// The delivery that carries `ask`.
    pub(crate) fn request(from: AgentId, content: Content, ask: Question) -> Self {
        let correlation = Some(ask.correlation);
        Self { correlation, ask: Some(Arc::new(ask)), ..Self::new(from, content) }
    }

    /// The answer to the request with this `correlation`.
    pub(crate) fn reply(from: AgentId, content: Content, correlation: Uuid) -> Self {
        Self { correlation: Some(correlation), ..Self::new(from, content) }
    }

    /// An inbox accepted it as `id`.
    pub(crate) fn queued_as(&mut self, id: DeliveryId) {
        self.id = id;
    }

    /// What names it, as sending it returned. A reply never enters an inbox, so its id names no
    /// delivery.
    pub fn id(&self) -> DeliveryId {
        self.id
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

    pub(crate) fn correlation(&self) -> Option<Uuid> {
        self.correlation
    }

    pub(crate) fn ask(&self) -> Option<&Arc<Ask>> {
        self.ask.as_ref().map(|question| &***question)
    }

    /// Whether the sender asked for a reply. Answer a request with
    /// [`Cx::reply`](crate::Cx::reply) or [`Endpoint::reply`]. Dropping the last clone of one
    /// unanswered fails it with [`Error::NoReply`], as does
    /// [`into_content`](Self::into_content) of that clone.
    pub fn is_request(&self) -> bool {
        self.ask.is_some()
    }

    /// Whether this is a request whose sender has stopped waiting for the reply: it has its
    /// reply, timed out, was cancelled, or finished. A policy can skip such a request. Always
    /// `false` for a delivery that is not a request.
    pub fn is_withdrawn(&self) -> bool {
        self.ask.as_ref().is_some_and(|ask| !ask.is_waiting())
    }
}

/// The inbox of an [`Endpoint`].
pub(crate) struct EndpointInbox {
    pub(crate) id: AgentId,
    state: Watched<InboxState>,
    /// Fires when the endpoint is dropped, so requests it holds fail rather than wait.
    pub(crate) over: Signal,
}

#[derive(Default)]
struct InboxState {
    queue: VecDeque<Delivery>,
    /// How many deliveries it has accepted.
    accepted: u64,
    /// No more deliveries are accepted.
    closed: bool,
}

impl InboxState {
    fn take(&mut self) -> Result<Option<Delivery>> {
        match self.queue.pop_front() {
            Some(delivery) => Ok(Some(delivery)),
            None if self.closed => Err(Error::Closed),
            None => Ok(None),
        }
    }
}

impl EndpointInbox {
    /// Queue `delivery`. Fails with [`Error::Closed`] once the inbox is closed.
    pub(crate) fn deliver(&self, mut delivery: Delivery) -> Result<DeliveryId> {
        let mut after = After::default();
        let queued = self.state.change(&mut after, |state| {
            if state.closed {
                return Err(delivery);
            }
            state.accepted += 1;
            let id = DeliveryId::new(Uuid::from(self.id), state.accepted);
            delivery.queued_as(id);
            state.queue.push_back(delivery);
            Ok(id)
        });
        after.run();
        queued.map_err(|_| Error::Closed)
    }

    /// Accept no more deliveries. Those queued are still received.
    pub(crate) fn close(&self) {
        let mut after = After::default();
        self.state.change(&mut after, |state| state.closed = true);
        after.run();
    }

    /// The endpoint is gone: drop what is queued, and fail the requests made to it.
    fn end(&self) {
        let mut after = After::default();
        let queued = self.state.change(&mut after, |state| {
            state.closed = true;
            std::mem::take(&mut state.queue)
        });
        self.over.fire(&mut after);
        for delivery in queued {
            after.release(delivery);
        }
        after.run();
    }

    fn try_recv(&self) -> Result<Option<Delivery>> {
        self.state.with(InboxState::take)
    }

    async fn recv(&self) -> Result<Delivery> {
        self.state.until(|state| state.take().transpose()).await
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
/// is being validated, leaves the reservation as it was, so the spawn can be retried. A spawn that
/// fails while journaling the agent's spawn, as when the journal refuses it with
/// [`Error::AlreadyJournaled`], consumes it, and so does one dropped once the agent has taken it.
/// Once an agent has taken it, the spawning agent itself included, spawning into it again fails
/// with [`Error::InvalidSpawn`], as does spawning into one reserved in another harness. Dropping
/// the reservation before an agent takes it, or shutting the harness down before then, closes it,
/// unregisters the id, fails requests sent to it with [`Error::NoReply`], and reports each delivery
/// still queued in it as a [`DeliveryDropped`](crate::event::DeliveryDropped); after that, dropping
/// it does nothing.
pub struct InboxReservation {
    reservation: Arc<Reservation>,
}

/// The agent an inbox is reserved for, whose registration ends when the last [`InboxReservation`]
/// sharing it drops unless the agent has started.
struct Reservation {
    driver: Arc<Driver>,
}

impl InboxReservation {
    /// Reserve an inbox under `id`. Fails with [`Error::DuplicateAgent`] if `id` is already
    /// registered.
    pub(crate) fn new(rt: &Arc<RuntimeShared>, id: AgentId) -> Result<Self> {
        let driver = Driver::new(rt.clone(), id);
        rt.router.register(id, Route::Agent(driver.clone()))?;
        // After registering, so that a shutdown either sees it there or is seen here.
        if rt.is_shutting_down() {
            driver.end_unstarted();
        }
        Ok(Self { reservation: Arc::new(Reservation { driver }) })
    }

    /// The id the spawned agent will take.
    pub fn id(&self) -> AgentId {
        self.reservation.driver.id
    }

    /// Another handle on the same reservation, which stays registered while either is alive.
    pub(crate) fn share(&self) -> Self {
        Self { reservation: self.reservation.clone() }
    }

    pub(crate) fn driver(&self) -> &Arc<Driver> {
        &self.reservation.driver
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.driver.end_unstarted();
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
    inbox: Arc<EndpointInbox>,
    router: Arc<Router>,
}

impl Endpoint {
    pub(crate) fn new(router: Arc<Router>) -> Self {
        let inbox = Arc::new(EndpointInbox {
            id: AgentId::new(),
            state: Watched::default(),
            over: Signal::default(),
        });
        let route = Route::Endpoint(inbox.clone());
        router.register(inbox.id, route).expect("a fresh id is never registered");
        Self { inbox, router }
    }

    /// Accept no deliveries.
    pub(crate) fn close(&self) {
        self.inbox.close();
    }

    /// Its id, which [`Delivery::from`] reports for what it sends.
    pub fn id(&self) -> AgentId {
        self.inbox.id
    }

    /// The next delivery sent to it, waiting for one. Fails with [`Error::Closed`] once its inbox
    /// is closed and drained, as [`Harness::shutdown`](crate::Harness::shutdown) leaves it.
    /// Cancel-safe: dropping the future loses no delivery.
    pub async fn recv(&self) -> Result<Delivery> {
        self.inbox.recv().await
    }

    /// The next queued delivery, or `None` if nothing is queued. Fails with [`Error::Closed`]
    /// once its inbox is closed and drained.
    pub fn try_recv(&self) -> Result<Option<Delivery>> {
        self.inbox.try_recv()
    }

    /// Send `content` to agent or endpoint `to`, and return its id among the deliveries `to`
    /// accepted. Fails with [`Error::Unreachable`] when nothing at `to` accepts deliveries, and
    /// with [`Error::Failed`] for content that nests more than 127 levels deep.
    pub fn send(&self, to: AgentId, content: Content) -> Result<DeliveryId> {
        let content = checked_content(content, "the content")?;
        self.router.deliver(to, Delivery::new(self.id(), content))
    }

    /// Close the inbox of agent or endpoint `to`, so it takes no more input: what is queued there
    /// is still received, then receiving fails with [`Error::Closed`], and later sends to `to`
    /// fail. What an agent does then is up to its policy;
    /// [`AgentHandle::cancel`](crate::AgentHandle::cancel) stops it at once. Closing an inbox that
    /// is already closed succeeds. Fails with [`Error::Unreachable`] when nothing is registered
    /// at `to`.
    pub fn close_inbox(&self, to: AgentId) -> Result<()> {
        self.router.close(to)
    }

    /// Cancel agent `to` and its descendants, as
    /// [`AgentHandle::cancel`](crate::AgentHandle::cancel) does. Fails with
    /// [`Error::Unreachable`] when no agent is running at `to`.
    pub fn cancel(&self, to: AgentId) -> Result<()> {
        self.router.cancel(to)
    }

    /// Interrupt the work agent `to` has in progress, without ending the agent, as
    /// [`AgentHandle::interrupt`](crate::AgentHandle::interrupt) does with `note`. Fails as it
    /// does, and with [`Error::Unreachable`] when no agent is running at `to`.
    pub fn interrupt(&self, to: AgentId, note: Option<Content>) -> Interrupting {
        self.router.interrupt(to, None, note)
    }

    /// Interrupt the work of agent `to` that serves `delivery`, as
    /// [`AgentHandle::interrupt_delivery`](crate::AgentHandle::interrupt_delivery) does with
    /// `note`. Fails as it does, and with [`Error::Unreachable`] when no agent is running at `to`.
    pub fn interrupt_delivery(
        &self,
        to: AgentId,
        delivery: DeliveryId,
        note: Option<Content>,
    ) -> Interrupting {
        self.router.interrupt(to, Some(delivery), note)
    }

    /// Send `content` to `to` and wait up to `timeout` for the recipient to answer with
    /// [`Cx::reply`](crate::Cx::reply). Pass [`Duration::MAX`] to wait as long as the recipient
    /// runs. The request is queued when the returned future is first polled. The reply is handed
    /// straight to this call and never enters this endpoint's inbox. Dropping the future withdraws
    /// the request, whose answer is then refused.
    ///
    /// Fails with [`Error::NoReply`] if the recipient stops without replying or drops the request
    /// unanswered, [`Error::ErrorReply`] if it answers with
    /// [`reply_error`](crate::Cx::reply_error), and [`Error::TimedOut`] once `timeout` expires. A
    /// reply that arrives after a failure is refused. Fails at once, sending nothing, with
    /// [`Error::Unreachable`] when nothing at `to` accepts deliveries, and with [`Error::Failed`]
    /// for content that nests more than 127 levels deep.
    pub async fn request(
        &self,
        to: AgentId,
        content: Content,
        timeout: Duration,
    ) -> Result<Delivery> {
        request(Requester::Endpoint(self.id()), &self.router, to, content, timeout).await
    }

    /// Answer `to` with `content`. Fails with [`Error::NotARequest`] if its sender did not ask for
    /// a reply, [`Error::RequestWithdrawn`] if the sender stopped waiting, and [`Error::Failed`],
    /// leaving the request to be answered, for content that nests more than 127 levels deep.
    pub fn reply(&self, to: &Delivery, content: Content) -> Result<()> {
        reply(self.id(), to, Ok(content))
    }

    /// Answer `to` with `error`: the requester's `request` fails with [`Error::ErrorReply`]
    /// holding it, or with `error` itself if that is an `ErrorReply`. Fails as
    /// [`reply`](Self::reply) does.
    pub fn reply_error(&self, to: &Delivery, error: Error) -> Result<()> {
        reply(self.id(), to, Err(error))
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.router.unregister(self.id());
        self.inbox.end();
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
    use crate::Harness;
    use crate::NoopJournal;
    use crate::content::text_content;

    fn harness() -> Harness {
        Harness::builder(Arc::new(NoopJournal)).build()
    }

    #[tokio::test]
    async fn dropping_an_unspawned_reservation_unregisters_its_inbox() {
        let harness = harness();
        let sender = harness.endpoint();
        let reservation = harness.reserve_inbox();
        let id = reservation.id();
        sender.send(id, text_content("queued")).unwrap();
        drop(reservation);
        let err = sender.send(id, text_content("hi")).unwrap_err();
        assert!(matches!(err, Error::Unreachable(got) if got == id), "got: {err:?}");
        let err = sender.close_inbox(id).unwrap_err();
        assert!(matches!(err, Error::Unreachable(got) if got == id), "got: {err:?}");
        assert_eq!(harness.reserve_inbox_at(id).unwrap().id(), id);
    }

    #[tokio::test]
    async fn reserving_a_registered_id_fails() {
        let harness = harness();
        let reservation = harness.reserve_inbox();
        let err = harness.reserve_inbox_at(reservation.id()).unwrap_err();
        assert!(
            matches!(err, Error::DuplicateAgent(got) if got == reservation.id()),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn a_request_to_an_inbox_dropped_unanswered_fails_with_no_reply() {
        let harness = harness();
        let me = harness.endpoint();
        let reservation = harness.reserve_inbox();
        let to = reservation.id();
        let request = me.request(to, text_content("q"), Duration::MAX);
        let drop_inbox = async move {
            tokio::task::yield_now().await;
            drop(reservation);
        };
        let (result, ()) = tokio::join!(request, drop_inbox);
        assert!(matches!(result, Err(Error::NoReply(id)) if id == to), "got: {result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_times_out_and_its_late_reply_is_refused() {
        let harness = harness();
        let (asker, answerer) = (harness.endpoint(), harness.endpoint());
        let result = asker.request(answerer.id(), text_content("q"), Duration::from_secs(5)).await;
        assert!(matches!(result, Err(Error::TimedOut)), "got: {result:?}");
        let request = answerer.recv().await.unwrap();
        assert!(request.is_withdrawn());
        let late = answerer.reply(&request, text_content("a"));
        assert!(matches!(late, Err(Error::RequestWithdrawn)), "got: {late:?}");
    }

    #[tokio::test]
    async fn endpoints_request_and_reply() {
        let harness = harness();
        let (asker, answerer) = (harness.endpoint(), harness.endpoint());
        let ask = asker.request(answerer.id(), text_content("ping"), Duration::MAX);
        let answer = async {
            let request = answerer.recv().await.unwrap();
            assert_eq!(request.from(), asker.id());
            answerer.reply(&request, text_content("pong")).unwrap();
        };
        let (reply, ()) = tokio::join!(ask, answer);
        assert_eq!(reply.unwrap().text(), "pong");
        assert!(matches!(asker.try_recv(), Ok(None)), "a reply never enters the inbox");
    }

    #[tokio::test]
    async fn an_endpoint_closed_by_id_drains_then_fails() {
        let harness = harness();
        let (closer, closed) = (harness.endpoint(), harness.endpoint());
        let first = closer.send(closed.id(), text_content("first")).unwrap();
        let second = closer.send(closed.id(), text_content("second")).unwrap();
        assert_ne!(first, second);
        closer.close_inbox(closed.id()).unwrap();
        closer.close_inbox(closed.id()).unwrap();
        let err = closer.send(closed.id(), text_content("late")).unwrap_err();
        assert!(matches!(err, Error::Unreachable(id) if id == closed.id()), "got: {err:?}");
        let received = closed.recv().await.unwrap();
        assert_eq!((received.id(), received.text().as_str()), (first, "first"));
        assert_eq!(closed.try_recv().unwrap().unwrap().id(), second);
        assert!(matches!(closed.recv().await, Err(Error::Closed)));
        assert!(matches!(closed.try_recv(), Err(Error::Closed)));
    }
}
