//! Requests between agents, and their replies.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::future::poll_fn;
use std::ops::Deref;
use std::sync::Arc;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use parking_lot::Mutex;
use uuid::Uuid;

use crate::content::Content;
use crate::depth::checked_content;
use crate::driver::Driver;
use crate::error::Error;
use crate::error::Result;
use crate::foreign::contained;
use crate::foreign::discard;
use crate::id::AgentId;
use crate::mailbox::Delivery;
use crate::router::Router;
use crate::watched::Stop;

/// One request, shared by the call that made it and the delivery that carries it. It is answered or
/// withdrawn, once and never both: an answer its sender was told arrived is the one the request
/// returns.
pub(crate) struct Ask {
    pub(crate) correlation: Uuid,
    state: Mutex<AskState>,
}

enum AskState {
    /// The call waits, and the agent it blocks is recorded as waiting.
    Waiting {
        waker: Option<Waker>,
        wait: Option<Wait>,
    },
    Answered(Result<Delivery>),
    Over,
}

impl std::fmt::Debug for Ask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ask").field("correlation", &self.correlation).finish_non_exhaustive()
    }
}

impl Ask {
    fn new(wait: Option<Wait>) -> Arc<Self> {
        let state = AskState::Waiting { waker: None, wait };
        Arc::new(Self { correlation: Uuid::now_v7(), state: Mutex::new(state) })
    }

    /// Hand the request its answer. Fails with [`Error::RequestWithdrawn`] unless it still waits.
    pub(crate) fn answer(&self, answer: Result<Delivery>) -> Result<()> {
        let mut state = self.state.lock();
        if !matches!(*state, AskState::Waiting { .. }) {
            return Err(Error::RequestWithdrawn);
        }
        let waited = std::mem::replace(&mut *state, AskState::Answered(answer));
        drop(state);
        let AskState::Waiting { waker, wait } = waited else { unreachable!("it was waiting") };
        // The sender no longer waits, so whoever answered may now make a request to it.
        drop(wait);
        if let Some(waker) = waker {
            let _ = contained(|| waker.wake());
        }
        Ok(())
    }

    /// End the wait, and return the answer if there is one.
    fn withdraw(&self) -> Option<Result<Delivery>> {
        let ended = std::mem::replace(&mut *self.state.lock(), AskState::Over);
        match ended {
            AskState::Answered(answer) => Some(answer),
            over => {
                discard(over);
                None
            }
        }
    }

    pub(crate) fn is_waiting(&self) -> bool {
        matches!(*self.state.lock(), AskState::Waiting { .. })
    }

    /// Wait until it is answered.
    async fn answered(&self) {
        poll_fn(|cx| {
            // Cloned and dropped without the lock, since that runs its owner's code.
            let mine = cx.waker().clone();
            let mut state = self.state.lock();
            let AskState::Waiting { waker, .. } = &mut *state else { return Poll::Ready(()) };
            let previous = waker.replace(mine);
            drop(state);
            discard(previous);
            Poll::Pending
        })
        .await;
    }
}

/// The right to answer a request to `to`, which the clones of the delivery that carries it share.
/// Once nobody has it the request fails.
#[derive(Debug)]
pub(crate) struct Question {
    pub(crate) ask: Arc<Ask>,
    pub(crate) to: AgentId,
}

impl Deref for Question {
    type Target = Arc<Ask>;

    fn deref(&self) -> &Arc<Ask> {
        &self.ask
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        // It may be answered or withdrawn already.
        let _ = self.ask.answer(Err(Error::NoReply(self.to)));
    }
}

/// Withdraws a request whose call is dropped.
struct Withdraw(Arc<Ask>);

impl Drop for Withdraw {
    fn drop(&mut self) {
        discard(self.0.withdraw());
    }
}

/// Who makes a request.
pub(crate) enum Requester<'a> {
    /// An agent, whose stop ends the wait with [`Error::Cancelled`] and whose finish ends it with
    /// [`Error::Closed`], once `scope`, which the request is made in, has stopped too. Its wait
    /// counts toward a cycle if `blocks`.
    Agent { driver: &'a Driver, scope: &'a Stop, blocks: bool },
    /// An endpoint.
    Endpoint(AgentId),
}

/// Send `content` to `to` as a request and wait for its reply.
pub(crate) async fn request(
    requester: Requester<'_>,
    router: &Router,
    to: AgentId,
    content: Content,
    timeout: Duration,
) -> Result<Delivery> {
    let content = checked_content(content, "the content")?;
    let (me, agent, blocks) = match requester {
        Requester::Agent { driver, scope, blocks } => (driver.id, Some((driver, scope)), blocks),
        Requester::Endpoint(id) => (id, None, false),
    };
    if agent.is_some() && me == to {
        return Err(Error::RequestToSelf);
    }
    if agent.is_some_and(|(agent, _)| agent.over.is_fired()) {
        return Err(Error::Closed);
    }
    let route = router.route(to)?;
    let wait = if blocks { Some(router.wait(me, to)?) } else { None };
    let ask = Ask::new(wait);
    let _withdraw = Withdraw(ask.clone());
    route.deliver(Delivery::request(me, content, Question { ask: ask.clone(), to }))?;
    let ended = async {
        let Some((agent, scope)) = agent else { return std::future::pending().await };
        // The agent's finish stops it too. A call that must finish outlives either.
        agent.stopped.signal().wait().await;
        scope.signal().wait().await;
        agent.stop_cause().map_or(Error::Closed, |_| Error::Cancelled)
    };
    let failure = tokio::select! {
        biased;
        () = ask.answered() => None,
        error = ended => Some(error),
        () = route.over().wait() => Some(Error::NoReply(to)),
        () = router.executor.sleep(timeout) => Some(Error::TimedOut),
    };
    // An answer that came first counts, whatever else ended the wait.
    match (ask.withdraw(), failure) {
        (Some(answer), _) => answer,
        (None, Some(error)) => Err(error),
        (None, None) => Err(Error::Closed),
    }
}

/// Answer `to` from `me`: its request returns the content, or fails with [`Error::ErrorReply`]
/// holding the error, or with `error` itself if it is one, so that errors passed on do not nest.
pub(crate) fn reply(me: AgentId, to: &Delivery, answer: Result<Content>) -> Result<()> {
    let answer = match answer {
        Ok(content) => Ok(checked_content(content, "the reply")?),
        error => error,
    };
    let ask = to.ask().ok_or(Error::NotARequest)?;
    ask.answer(match answer {
        Ok(content) => Ok(Delivery::reply(me, content, ask.correlation)),
        Err(error @ Error::ErrorReply(_)) => Err(error),
        Err(error) => Err(Error::ErrorReply(Arc::new(error))),
    })
}

/// For each agent with requests pending, the agents they wait on, once per request.
#[derive(Default)]
pub(crate) struct Waits(Mutex<HashMap<AgentId, Vec<AgentId>>>);

impl Waits {
    /// Record that `from` waits on a request to `to` until the returned guard drops. Fails with
    /// [`Error::RequestCycle`] when `to` already waits on `from`, directly or through other
    /// agents.
    pub(crate) fn wait(self: &Arc<Self>, from: AgentId, to: AgentId) -> Result<Wait> {
        let mut waits = self.0.lock();
        if let Some(path) = path(&waits, to, from) {
            return Err(Error::RequestCycle(std::iter::once(from).chain(path).collect()));
        }
        waits.entry(from).or_default().push(to);
        Ok(Wait { waits: self.clone(), from, to })
    }
}

/// A request's wait, recorded until dropped.
pub(crate) struct Wait {
    waits: Arc<Waits>,
    from: AgentId,
    to: AgentId,
}

impl Drop for Wait {
    fn drop(&mut self) {
        let mut waits = self.waits.0.lock();
        if let Some(targets) = waits.get_mut(&self.from) {
            if let Some(at) = targets.iter().position(|t| *t == self.to) {
                targets.swap_remove(at);
            }
            if targets.is_empty() {
                waits.remove(&self.from);
            }
        }
    }
}

/// The agents from `start` to `end`, `end` excluded, along the waits, if `start` waits on `end`
/// directly or through other agents.
fn path(
    waits: &HashMap<AgentId, Vec<AgentId>>,
    start: AgentId,
    end: AgentId,
) -> Option<Vec<AgentId>> {
    let mut came_from = HashMap::from([(start, start)]);
    let mut queue = std::collections::VecDeque::from([start]);
    while let Some(agent) = queue.pop_front() {
        for &next in waits.get(&agent).into_iter().flatten() {
            if next == end {
                let mut path = vec![agent];
                let mut at = agent;
                while at != start {
                    at = came_from[&at];
                    path.push(at);
                }
                path.reverse();
                return Some(path);
            }
            if let Entry::Vacant(slot) = came_from.entry(next) {
                slot.insert(agent);
                queue.push_back(next);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::text_content;

    #[test]
    fn a_wait_that_closes_a_cycle_fails_and_names_it() {
        let waits = Arc::new(Waits::default());
        let [a, b, c] = [AgentId::new(), AgentId::new(), AgentId::new()];
        let ab = waits.wait(a, b).unwrap();
        let _bc = waits.wait(b, c).unwrap();
        let err = waits.wait(c, a).err().unwrap();
        assert!(matches!(&err, Error::RequestCycle(cycle) if *cycle == [c, a, b]), "{err:?}");
        let ac = waits.wait(a, c).unwrap();

        drop(ab);
        let err = waits.wait(c, a).err().unwrap();
        assert!(matches!(&err, Error::RequestCycle(cycle) if *cycle == [c, a]), "{err:?}");
        drop(ac);
        let _ca = waits.wait(c, a).unwrap();
        assert!(!waits.0.lock().contains_key(&a), "a dropped wait is forgotten");
    }

    #[test]
    fn an_answered_request_waits_on_nobody_and_keeps_its_first_answer() {
        let waits = Arc::new(Waits::default());
        let [asker, answerer] = [AgentId::new(), AgentId::new()];
        let ask = Ask::new(Some(waits.wait(asker, answerer).unwrap()));
        let question = Question { ask: ask.clone(), to: answerer };
        let to = Delivery::request(asker, text_content("q"), question);
        reply(answerer, &to, Ok(text_content("a"))).unwrap();
        waits.wait(answerer, asker).expect("the asker has its answer");
        let second = reply(answerer, &to, Ok(text_content("b")));
        assert!(matches!(second, Err(Error::RequestWithdrawn)), "{second:?}");
        assert_eq!(ask.withdraw().unwrap().unwrap().text(), "a");
    }
}
