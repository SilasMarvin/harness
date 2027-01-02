//! An agent's tasks. One, the pump, makes the agent's writes in order and starts the others: the
//! policy, its tool calls, and the recovery of calls a resume answers. The pump is the last to end.
//! Each of them reports its end to the kernel even if its executor drops it.

use std::future::Future;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use futures::future::BoxFuture;
use harness_kernel::CallEnd;
use harness_kernel::CallId;
use harness_kernel::Input;
use harness_kernel::Ticket;
use harness_kernel::Written;

use super::Answer;
use super::Asked;
use super::Body;
use super::CallScope;
use super::Driver;
use super::Failure;
use super::Inner;
use super::Pump;
use super::Start;
use super::Waiting;
use super::Work;
use super::batch::Batch;
use super::batch::checked_result;
use super::ended_without_result;
use super::lost_task;
use crate::after::After;
use crate::content::Message;
use crate::content::Role;
use crate::content::ToolUse;
use crate::cx::Cx;
use crate::depth::MAX_DEPTH;
use crate::depth::dismantle_tool_value;
use crate::depth::tool_value_fits;
use crate::error::Error;
use crate::error::Result;
use crate::error::ToolError;
use crate::event::ModelAttemptDiscarded;
use crate::event::ToolCallOrigin;
use crate::event::ToolCallStarted;
use crate::foreign;
use crate::foreign::Guarded;
use crate::harness::Running;
use crate::journal::append;
use crate::middleware::ToolCallReq;
use crate::router::AGENT_TASK;
use crate::subscription::Event;
use crate::terminal::run_tool_chain;
use crate::tool::ToolSet;
use crate::tool::ToolValue;
use crate::tool::UnansweredCall;

/// Start the agent's pump, unless it has one or is over.
pub(crate) fn start_pump(driver: &Arc<Driver>) {
    let start = driver.with(|inner, _| {
        let start = matches!(inner.pump, Pump::Idle) && !inner.over;
        if start {
            inner.pump = Pump::Running(None);
        }
        start
    });
    if start {
        let pump = PumpGuard { driver: driver.clone(), done: false };
        driver.run_task(pump.run());
    }
}

/// What the pump does next.
enum Next {
    Work(Work),
    Wait,
    /// The agent is over, or, made by [`Cx::for_test`], has nothing to do for now.
    End,
}

struct PumpGuard {
    driver: Arc<Driver>,
    done: bool,
}

/// A journal append in progress, and what it appends.
struct Append {
    batch: Batch,
    ended: Guarded<BoxFuture<'static, Result<()>>>,
}

impl PumpGuard {
    async fn run(mut self) {
        let mut append = None;
        poll_fn(|cx| self.poll(cx, &mut append)).await;
        self.done = true;
        if self.driver.inner.lock().over {
            self.driver.end();
        }
    }

    fn poll(&self, cx: &mut Context<'_>, append: &mut Option<Append>) -> Poll<()> {
        loop {
            if let Some(Append { ended, .. }) = append
                && let Poll::Ready(result) = ended.as_mut().poll(cx)
            {
                let Append { batch, .. } = append.take().expect("it was just polled");
                self.driver.written(batch, result);
            }
            match self.driver.next_work(cx.waker().clone()) {
                Next::Work(Work::Write(batch)) => *append = Some(self.driver.append(batch)),
                Next::Work(work) => self.driver.start_work(work),
                Next::Wait => return Poll::Pending,
                Next::End => return Poll::Ready(()),
            }
        }
    }
}

impl Drop for PumpGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.driver.with(|inner, after| {
            if let Pump::Running(waker) = std::mem::replace(&mut inner.pump, Pump::Lost) {
                after.release_waker(waker);
            }
            if inner.over {
                after.end(self.driver.clone());
                return;
            }
            let work = std::mem::take(&mut inner.work);
            if inner.writing && !work.iter().any(|work| matches!(work, Work::Write(_))) {
                // The append it was making.
                inner.lose_changes(ended_without_result(), after);
                inner.owed.push_back(Input::Written(Written::Failed));
            }
            for work in work {
                inner.undone(work, after);
            }
            inner.settle(after);
            if inner.left {
                after.end(self.driver.clone());
            }
        });
    }
}

impl Inner {
    /// Answer for `work`, which nothing will do.
    pub(super) fn undone(&mut self, work: Work, after: &mut After) {
        let ended = match work {
            Work::Write(batch) => {
                after.release(batch.events);
                self.lose_changes(ended_without_result(), after);
                Input::Written(Written::Failed)
            }
            Work::Policy(start) => {
                after.release(start);
                Input::Returned
            }
            Work::Call { dispatch, call } => {
                if let Some(run) = self.calls.remove(&(dispatch, call)) {
                    self.leave(run.scope, after);
                }
                Input::CallEnded { dispatch, call, end: CallEnd::Stopped }
            }
            Work::Recover(call) => Input::Recovered(call),
        };
        self.owed.push_back(ended);
    }

    /// Answer for each call whose task was lost, once the sub-agents it had have ended.
    pub(super) fn lost_calls_ended(&mut self) {
        let scopes = &self.scopes;
        let ended = self.calls.extract_if(|_, run| run.lost && scopes.is_empty(run.scope));
        self.owed.extend(ended.map(|((dispatch, call), _)| Input::CallEnded {
            dispatch,
            call,
            end: CallEnd::Stopped,
        }));
    }

    /// The tools the calls of dispatch `op` may run: those its reply's request let the model call,
    /// and every tool of the agent's for a message that is no reply.
    fn dispatchable(&mut self, op: Ticket) -> Arc<ToolSet> {
        if let Some((dispatch, tools)) = &self.dispatched
            && *dispatch == op
        {
            return tools.clone();
        }
        let tools = self.facts.as_ref().expect("the agent has started").tools.clone();
        let last = self.live.history.iter().rfind(|m| m.role == Role::Assistant);
        let reply = self.live.last_reply.as_ref();
        let offered = reply
            .filter(|reply| last.is_some_and(|last| Arc::ptr_eq(&reply.outcome.message, last)))
            .and_then(|reply| reply.outcome.offered.as_deref());
        let tools = match offered {
            Some(names) => Arc::new(tools.only(names)),
            None => tools,
        };
        self.dispatched = Some((op, tools.clone()));
        tools
    }
}

impl Driver {
    /// Ask for the event `body` to be journaled. An agent that `Cx::for_test` made has a pump only
    /// while it records, so nothing of it but that keeps a shutdown waiting: it fails with
    /// [`Error::Closed`] once one has begun.
    pub(crate) fn record(self: &Arc<Self>, body: Body) -> Result<Waiting> {
        let test = self.inner.lock().test;
        // Until its pump does so.
        let _running = test.then(|| self.rt.enter()).transpose().map_err(|_| Error::Closed)?;
        let recorded = self.ask(Asked::Record, vec![body], |op, _| Input::Record { op });
        start_pump(self);
        Ok(recorded)
    }

    /// Journal what an attempt that was discarded used, unless the agent has finished. Nothing
    /// waits for it.
    pub(crate) fn attempt_discarded(self: &Arc<Self>, attempt: ModelAttemptDiscarded) {
        let test = self.inner.lock().test;
        let Ok(_running) = test.then(|| self.rt.enter()).transpose() else { return };
        self.with(|inner, after| {
            inner.hear(after);
            inner.discard(attempt);
            inner.settle(after);
        });
        start_pump(self);
    }

    /// Run `task` as one the runtime waits for when it shuts down.
    fn run_task(&self, task: impl Future<Output = ()> + Send + 'static) {
        let task = Tracked { task: Guarded::new(Box::pin(task)), _running: self.rt.track() };
        self.rt.executor().spawn(Box::pin(task));
    }

    /// What the pump is to do, or `waker` to be woken when there is something.
    fn next_work(&self, waker: Waker) -> Next {
        self.with(|inner, after| {
            let next = if inner.over {
                for work in std::mem::take(&mut inner.work) {
                    after.release(work);
                }
                Next::End
            } else if let Some(work) = inner.work.pop_front() {
                Next::Work(work)
            } else if inner.test && !inner.writing {
                inner.over = inner.left;
                Next::End
            } else {
                Next::Wait
            };
            let (now, unused) = match next {
                Next::Wait => (Pump::Running(Some(waker)), None),
                Next::End if !inner.over => (Pump::Idle, Some(waker)),
                Next::Work(_) | Next::End => (Pump::Running(None), Some(waker)),
            };
            after.release_waker(unused);
            if let Pump::Running(waker) = std::mem::replace(&mut inner.pump, now) {
                after.release_waker(waker);
            }
            next
        })
    }

    fn append(&self, batch: Batch) -> Append {
        let journal = self.rt.journal();
        let durable: Vec<Arc<Event>> =
            batch.events.iter().filter(|event| event.is_durable()).cloned().collect();
        Append { batch, ended: Guarded::new(Box::pin(append(journal, durable))) }
    }

    /// The append of `batch` ended with `result`. Subscribers get its events before anyone else
    /// can learn that it is durable. What they then ask of the agent shows what the write changed,
    /// and with its last event it no longer counts as live and its id is free.
    fn written(&self, batch: Batch, result: Result<()>) {
        self.with(|inner, after| {
            let written = match result {
                Ok(()) => {
                    let replaced = inner.apply_changes();
                    // Before the next write takes what it holds from `given`.
                    if replaced || inner.has_unused_ids() {
                        inner.forget_ids();
                    }
                    if batch.starts {
                        inner.listed = true;
                    } else if inner.finishing {
                        inner.listed = false;
                        drop(inner.reserved.take());
                    }
                    let publish = |after: &mut After| {
                        for event in batch.events {
                            self.rt.events.queue(event, after);
                        }
                    };
                    if inner.finishing {
                        // What was sent to a spawn that failed comes before its finish. The policy
                        // of any other agent has returned, which closed its inbox.
                        inner.state_closed(after);
                        let route = self.rt.router.retire(self, || publish(&mut *after));
                        after.release(route);
                        inner.silent = true;
                    } else {
                        publish(after);
                    }
                    Written::Durable
                }
                Err(error) => {
                    // Only a start is refused.
                    let refused =
                        matches!(error, Error::AlreadyJournaled(_) | Error::StaleResume(_));
                    inner.lose_changes(Failure::of_core(error), after);
                    if refused { Written::Refused } else { Written::Failed }
                }
            };
            inner.input(Input::Written(written), after);
        });
    }

    fn start_work(self: &Arc<Self>, work: Work) {
        match work {
            Work::Write(_) => {}
            Work::Policy(start) => {
                let policy = PolicyGuard(self.clone());
                self.run_task(async move {
                    let result = run_policy(&policy.0, *start).await;
                    policy.0.returned(checked_result(result));
                });
            }
            Work::Call { dispatch, call } => self.start_call(dispatch, call),
            Work::Recover(call) => {
                let recovery = RecoveryGuard { driver: self.clone(), call };
                self.run_task(async move { recovery.run().await });
            }
        }
    }

    fn start_call(self: &Arc<Self>, dispatch: Ticket, call: CallId) {
        let guard = CallGuard { driver: self.clone(), dispatch, call };
        let scope = self.with(|inner, _| inner.calls.get(&(dispatch, call)).map(|run| run.scope));
        let Some(scope) = scope else { return };
        let scope = CallScope::new(self.clone(), scope);
        let started = self.with(|inner, after| {
            inner.calls.get(&(dispatch, call)).filter(|run| !run.cut)?;
            let stop = inner.scopes.stop_of(scope.id());
            let ToolUse { id, name, input } = inner.tool_use(call)?.clone();
            let agent = inner.id;
            inner.emit(
                ToolCallStarted {
                    agent,
                    tool_use: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    origin: ToolCallOrigin::Model,
                },
                after,
            );
            let facts = inner.facts.clone()?;
            let tools = inner.dispatchable(dispatch);
            let cx =
                Cx::for_tool_use(self, &facts, &id, (dispatch, call), scope.id(), stop.clone());
            let req = ToolCallReq { id, name, input, tools, cx };
            Some((stop, facts.tool_chain.clone(), req))
        });
        let Some((stop, chain, req)) = started else { return };
        self.run_task(AGENT_TASK.scope(self.id, async move {
            let result = run_tool_chain(&stop, chain, req).await;
            scope.close().await;
            guard.ended(result);
        }));
    }
}

/// Reports that the policy returned if the task running it is lost.
struct PolicyGuard(Arc<Driver>);

impl Drop for PolicyGuard {
    fn drop(&mut self) {
        self.0.returned(Err(lost_task()));
    }
}

/// A task that a shutdown waits for, until all it holds is dropped.
struct Tracked {
    task: Guarded<BoxFuture<'static, ()>>,
    _running: Running,
}

impl Future for Tracked {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.task.as_mut().poll(cx)
    }
}

async fn run_policy(driver: &Arc<Driver>, start: Start) -> Result<Arc<Message>> {
    let Start { policy, mut session, brought } = start;
    session.show();
    session.restored = session.history().len() - brought;
    let session = &mut session;
    let result = AGENT_TASK.scope(driver.id, foreign::run(|| policy.run(session))).await;
    result.unwrap_or_else(|panic| Err(Error::AgentTaskFailed(format!("policy panicked: {panic}"))))
}

/// Reports the end of a tool call, once: as stopped if its task is lost, or was not to start, and
/// then once the sub-agents it had have ended.
struct CallGuard {
    driver: Arc<Driver>,
    dispatch: Ticket,
    call: CallId,
}

impl CallGuard {
    /// The call returned `result`, and all it started has ended.
    fn ended(&self, result: Result<ToolValue, ToolError>) {
        let result = checked_value(result);
        self.driver.with(|inner, after| {
            // First and once, since hearing of it forgets what no write is to use.
            inner.hear(after);
            let Some(run) = inner.calls.remove(&(self.dispatch, self.call)) else { return };
            let end = match result {
                Err(ToolError::Cancelled(_)) if run.cut => CallEnd::Stopped,
                result => {
                    let newest = inner.ticket;
                    inner.returned.insert((self.dispatch, self.call), (answer(result), newest));
                    CallEnd::Returned
                }
            };
            let (dispatch, call) = (self.dispatch, self.call);
            inner.step(Input::CallEnded { dispatch, call, end }, after);
        });
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.driver.with(|inner, after| {
            if let Some(run) = inner.calls.get_mut(&(self.dispatch, self.call)) {
                run.lost = true;
                inner.hear(after);
                inner.lost_calls_ended();
                inner.settle(after);
            }
        });
    }
}

/// Reports the end of a call's recovery, also if its task is lost.
struct RecoveryGuard {
    driver: Arc<Driver>,
    call: CallId,
}

impl RecoveryGuard {
    /// Ask the call's tool for its result, until the recovery is stopped.
    async fn run(&self) {
        let (tool, tool_use, stop) = {
            let inner = self.driver.inner.lock();
            let tool_use = inner.tool_use(self.call).cloned();
            let tools = inner.facts.as_ref().map(|facts| facts.tools.clone());
            let tool = tools.zip(tool_use.as_ref()).and_then(|(tools, call)| tools.get(&call.name));
            (tool, tool_use, inner.recovery.clone())
        };
        let (Some(tool), Some(tool_use)) = (tool, tool_use) else { return };
        let (agent, journal) = (self.driver.id, self.driver.rt.journal());
        let unread = Arc::default();
        let turn = self.driver.turn();
        let call = UnansweredCall { agent, turn, tool_use, journal, unread: Arc::clone(&unread) };
        let recover = || tool.recover(call);
        let Some(recovered) = foreign::run_until(stop.signal(), recover).await else { return };
        if let Some(error) = unread.get() {
            // What stopped the agent ends the resume too.
            let _ = self.driver.lose_sub_agent(error.clone());
            return;
        }
        let answer = match recovered {
            Ok(None | Some(Err(ToolError::Cancelled(_)))) => return,
            Ok(Some(result)) => answer(checked_value(result)),
            Err(panic) => Answer::error(format!("tool panicked while recovering: {panic}"), None),
        };
        self.driver.with(|inner, _| inner.recovered.insert(self.call, answer));
    }
}

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        self.driver.input(Input::Recovered(self.call));
    }
}

/// `result`, or an error in its place if it nests too deep to be kept.
pub(crate) fn checked_value(result: Result<ToolValue, ToolError>) -> Result<ToolValue, ToolError> {
    let (value, refused) = match result {
        Ok(value) if !tool_value_fits(&value, MAX_DEPTH) => (value, "result"),
        Err(ToolError::Failed { value, .. }) if !tool_value_fits(&value, MAX_DEPTH) => {
            (*value, "error")
        }
        result => return result,
    };
    dismantle_tool_value(value);
    Err(ToolError::message(format!("the tool's {refused} nests more than {MAX_DEPTH} levels deep")))
}

/// `result` as a tool result holds it.
pub(crate) fn answer(result: Result<ToolValue, ToolError>) -> Answer {
    match result {
        Ok(value) => Answer { content: value.into_content(), is_error: false, error_kind: None },
        Err(ToolError::Failed { value, kind }) => {
            Answer { content: value.into_content(), is_error: true, error_kind: kind }
        }
        // What the tool heard of another agent: a call that is stopped itself has no answer.
        Err(error @ ToolError::Cancelled(_)) => Answer::error(error.to_string(), None),
    }
}
