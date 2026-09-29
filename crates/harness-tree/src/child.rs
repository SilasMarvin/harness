//! The child's side: spawning children for other services' links, cancelling them for the link's
//! owner, and reporting their finish.

use std::sync::Arc;

use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::AgentSpawned;
use harness_core::CancelCause;
use harness_core::CancelScope;
use harness_core::Error;
use harness_core::Message;
use harness_core::Record;
use harness_core::Result;

use crate::events::ChildCancelled;
use crate::events::ChildNotSpawned;
use crate::events::ChildSpawned;
use crate::events::FinishReported;
use crate::node::Shared;
use crate::node::last_finish;
use crate::node::reply_as;
use crate::protocol::CancelOutcome;
use crate::protocol::CancelReply;
use crate::protocol::ChildFinished;
use crate::protocol::ChildOutcome;
use crate::protocol::FinishAck;
use crate::protocol::Rejected;
use crate::protocol::SpawnChild;
use crate::protocol::SpawnOutcome;
use crate::protocol::SpawnReply;
use crate::state::Hosted;

/// A request's answer, or a rejection of it. The outer error is this service's own failure, which
/// gets no reply, so the requester retries.
pub(crate) type Answer<T> = Result<std::result::Result<T, Rejected>>;

impl Shared {
    /// Spawn the child of `request.link` under a scope this service holds, unless the link's
    /// owner cancelled it first or the link was used before. A second request for a link this
    /// service already spawned is answered `Spawned` without spawning again, so the owner can
    /// retry a request whose reply was lost.
    pub(crate) async fn on_spawn(self: &Arc<Self>, request: SpawnChild) -> Answer<SpawnReply> {
        let SpawnChild { link, payload } = request;
        if link.child_service != self.service {
            return Ok(Err(Rejected {
                reason: format!(
                    "the link names tree service {}, not {}",
                    link.child_service, self.service
                ),
            }));
        }
        let child = link.child;
        let refused = |outcome| Ok(Ok(SpawnReply { outcome }));
        let failed = |reason: String| refused(SpawnOutcome::Failed { reason });
        {
            let state = self.state.lock();
            if state.cancelled.contains(&(child, link.parent_service)) {
                return refused(SpawnOutcome::Cancelled);
            }
            match state.hosted.get(&child) {
                // The owner retrying a spawn whose reply it never received.
                Some(hosted) if hosted.parent_service == link.parent_service => {
                    return refused(SpawnOutcome::Spawned);
                }
                Some(_) => return refused(SpawnOutcome::Duplicate),
                None => {}
            }
        }
        let Some(factory) = self.factory.clone() else {
            return failed(format!("tree service {} spawns no children", self.service));
        };
        let harness = match self.harness() {
            Ok(harness) => harness,
            Err(e) => return failed(e.to_string()),
        };
        let mailbox = match harness.reserve(child) {
            Ok(mailbox) => mailbox,
            Err(Error::DuplicateAgent(_)) => return refused(SpawnOutcome::Duplicate),
            Err(e) => return failed(e.to_string()),
        };
        match self.load(child).await {
            Ok(records) if !records.is_empty() => return refused(SpawnOutcome::Duplicate),
            Ok(_) => {}
            Err(e) => return failed(e.to_string()),
        }
        let spec = match factory(&self.node(), &link, payload) {
            Ok(spec) => spec,
            Err(e) => return failed(e.to_string()),
        };
        let spawning = ChildSpawned {
            agent: self.service,
            child,
            parent: link.lineage.parent(),
            parent_service: link.parent_service,
        };
        self.record(spawning).await?;
        let scope = CancelScope::new();
        let spawned = harness
            .spawn(spec.agent)
            .history(spec.history)
            .child_of(link.lineage.clone())
            .under(&scope)
            .inbox(mailbox)
            .execute()
            .await;
        let handle = match spawned {
            Ok(handle) => handle,
            Err(e) => {
                self.record(ChildNotSpawned { agent: self.service, child }).await?;
                return failed(e.to_string());
            }
        };
        let mut hosted = Hosted::new(link.parent_service);
        hosted.scope = Some(scope);
        self.state.lock().hosted.insert(child, hosted);
        self.host(handle);
        refused(SpawnOutcome::Spawned)
    }

    /// Cancel `child` for `from`, which must own its link if this service hosts it. A child that
    /// is not running is tombstoned for `from`, so a later spawn for a link `from` owns is
    /// refused, and its own linked children are cancelled.
    pub(crate) async fn on_cancel(
        self: &Arc<Self>,
        from: Option<AgentId>,
        child: AgentId,
    ) -> Answer<CancelReply> {
        let Some(from) = from else {
            return Ok(Err(Rejected { reason: "a cancel must name its sender".into() }));
        };
        let known = {
            let state = self.state.lock();
            if let Some(owner) = state.hosted.get(&child).map(|h| h.parent_service) {
                if owner != from {
                    return Ok(Err(Rejected {
                        reason: format!(
                            "child {child} belongs to tree service {owner}, not {from}"
                        ),
                    }));
                }
            }
            state.cancelled.contains(&(child, from))
        };
        if !known {
            self.record(ChildCancelled { agent: self.service, child, by: from }).await?;
        }
        let (outcome, not_running) = {
            let mut state = self.state.lock();
            state.cancelled.insert((child, from));
            match state.hosted.get(&child) {
                Some(Hosted { scope: Some(scope), .. }) => {
                    scope.cancel();
                    (Some(CancelOutcome::Cancelled), false)
                }
                Some(Hosted { outcome: Some(outcome), .. }) => {
                    (Some(CancelOutcome::Finished { outcome: outcome.clone() }), true)
                }
                Some(_) => (None, true),
                None => (Some(CancelOutcome::Tombstoned), false),
            }
        };
        // A hosted child that is not running, and whose finish this service has not loaded yet
        // (as while it recovers), may have finished: its journal says.
        let outcome = match outcome {
            Some(outcome) => outcome,
            None => match finished_outcome(&self.load(child).await?) {
                Some(outcome) => {
                    if let Some(hosted) = self.state.lock().hosted.get_mut(&child) {
                        hosted.outcome.get_or_insert_with(|| outcome.clone());
                    }
                    CancelOutcome::Finished { outcome }
                }
                None => CancelOutcome::Tombstoned,
            },
        };
        // A running child's own watcher cancels its links; a child that is not running has none.
        if not_running {
            self.fan_out(child).await?;
        }
        Ok(Ok(CancelReply { outcome }))
    }

    pub(crate) async fn resume_child(
        self: &Arc<Self>,
        child: AgentId,
        agent: harness_core::Agent,
    ) -> Result<()> {
        {
            let state = self.state.lock();
            let Some(hosted) = state.hosted.get(&child) else {
                return Err(Error::InvalidSpawn(format!(
                    "tree service {} did not spawn child {child}",
                    self.service
                )));
            };
            if state.cancelled_by_owner(child) {
                return Err(Error::Cancelled);
            }
            if hosted.scope.is_some() {
                return Err(Error::DuplicateAgent(child));
            }
        }
        let records = self.load(child).await?;
        let finished = last_finish(&records)
            .is_some_and(|f| !stopped_by_shutdown(f.cancel_cause, f.error.as_deref()));
        if finished {
            return Err(Error::InvalidSpawn(format!(
                "child {child} finished; only a child stopped by a shutdown or crash is resumed"
            )));
        }
        let scope = CancelScope::new();
        let handle =
            self.harness()?.spawn(agent).resume_from(child).under(&scope).execute().await?;
        {
            let mut state = self.state.lock();
            // A cancel accepted while the resume was in flight found no scope to cancel.
            if state.cancelled_by_owner(child) {
                scope.cancel();
            }
            if let Some(hosted) = state.hosted.get_mut(&child) {
                hosted.scope = Some(scope);
                hosted.outcome = None;
            }
        }
        self.host(handle);
        Ok(())
    }

    /// Wait for the hosted child to finish, then report its finish to its link's owner unless the
    /// runtime's shutdown stopped it.
    fn host(self: &Arc<Self>, handle: AgentHandle) {
        let shared = self.clone();
        tokio::spawn(async move {
            let child = handle.id();
            let result = handle.join().await;
            let recorded = shared.load(child).await.ok();
            let recorded_cause = recorded.as_deref().and_then(last_finish).map(|f| f.cancel_cause);
            let cancel_cause = recorded_cause.unwrap_or(match &result {
                Err(Error::Cancelled) => Some(CancelCause::Cancelled),
                Err(Error::ShutDown) => Some(CancelCause::ShutDown),
                _ => None,
            });
            let outcome = ChildOutcome {
                message: result.as_ref().ok().map(|m| Message::clone(m)),
                error: result.err().map(|e| e.to_string()),
                cancel_cause,
            };
            let shut_down = stopped_by_shutdown(outcome.cancel_cause, outcome.error.as_deref());
            if let Some(hosted) = shared.state.lock().hosted.get_mut(&child) {
                hosted.scope = None;
                hosted.outcome = Some(outcome);
            }
            if !shut_down {
                shared.report_finish(child);
            }
        });
    }

    /// Report the finished `child` again if its last report left descendants open and none are
    /// open now.
    pub(crate) fn descendants_changed(self: &Arc<Self>, child: AgentId) {
        let due = {
            let state = self.state.lock();
            let reported_open = state.hosted.get(&child).is_some_and(|h| h.reported == Some(true));
            reported_open && !state.has_watched(child)
        };
        if due {
            self.report_finish(child);
        }
    }

    /// Tell the owner of the finished `child`'s link how it ended and whether its descendants
    /// are open, until the owner has acknowledged the current state, rejects the report, or this
    /// service stops. Does nothing while another report of `child` is in progress.
    fn report_finish(self: &Arc<Self>, child: AgentId) {
        {
            let mut state = self.state.lock();
            let Some(hosted) = state.hosted.get_mut(&child) else { return };
            if hosted.reporting {
                return;
            }
            hosted.reporting = true;
        }
        let shared = self.clone();
        tokio::spawn(async move {
            if !shared.reporting(child).await {
                shared.stop_reporting(child);
            }
        });
    }

    /// The loop of [`report_finish`](Self::report_finish). `true` once the owner has the current
    /// state, decided under the same lock that ends the report, so a change of the child's
    /// descendants after it starts a new one.
    async fn reporting(&self, child: AgentId) -> bool {
        let mut delay = self.retry.initial_backoff;
        loop {
            let (owner, outcome, descendants_open) = {
                let mut state = self.state.lock();
                let open = state.has_watched(child);
                let Some(hosted) = state.hosted.get_mut(&child) else { return false };
                let Some(outcome) = hosted.outcome.clone() else { return false };
                if hosted.reported == Some(false) || hosted.reported == Some(open) {
                    hosted.reporting = false;
                    return true;
                }
                (hosted.parent_service, outcome, open)
            };
            let finished = ChildFinished { child, outcome, descendants_open };
            if let Ok(reply) = self.request(owner, finished).await {
                if reply_as::<FinishAck>(&reply).is_some() {
                    let reported = FinishReported { agent: self.service, child, descendants_open };
                    if self.record(reported).await.is_err() {
                        return false;
                    }
                    if let Some(hosted) = self.state.lock().hosted.get_mut(&child) {
                        hosted.reported = Some(descendants_open);
                    }
                    delay = self.retry.initial_backoff;
                    continue;
                }
                if reply_as::<Rejected>(&reply).is_some() {
                    return false;
                }
            }
            if !self.backoff(&mut delay).await {
                return false;
            }
        }
    }

    fn stop_reporting(&self, child: AgentId) {
        if let Some(hosted) = self.state.lock().hosted.get_mut(&child) {
            hosted.reporting = false;
        }
    }

    /// Forget hosted children that never ran, and report again the finish of hosted children
    /// whose owner has not acknowledged its current state.
    pub(crate) async fn recover_children(self: &Arc<Self>) -> Result<()> {
        let hosted: Vec<AgentId> = self.state.lock().hosted.keys().copied().collect();
        for child in hosted {
            let records = self.load(child).await?;
            if !records.iter().any(|r| r.event.as_any().is::<AgentSpawned>()) {
                self.record(ChildNotSpawned { agent: self.service, child }).await?;
                self.state.lock().hosted.shift_remove(&child);
                continue;
            }
            let Some(outcome) = finished_outcome(&records) else { continue };
            if let Some(hosted) = self.state.lock().hosted.get_mut(&child) {
                hosted.outcome = Some(outcome);
            }
            self.report_finish(child);
        }
        Ok(())
    }
}

/// How a child ended, from its journal: `None` if it is running, never ran, or was stopped by a
/// shutdown or crash and so may be resumed.
fn finished_outcome(records: &[Record]) -> Option<ChildOutcome> {
    let finish = last_finish(records)?;
    if stopped_by_shutdown(finish.cancel_cause, finish.error.as_deref()) {
        return None;
    }
    Some(ChildOutcome {
        message: finish.message.as_deref().cloned(),
        error: finish.error.clone(),
        cancel_cause: finish.cancel_cause,
    })
}

/// Whether a child that finished with `cancel_cause` and `error` was stopped by its runtime's
/// shutdown, including a child that failed because a request of its was cut short by it. Such a
/// child is expected to be resumed, so its finish is not reported.
fn stopped_by_shutdown(cancel_cause: Option<CancelCause>, error: Option<&str>) -> bool {
    cancel_cause == Some(CancelCause::ShutDown) || error == Some(&Error::ShutDown.to_string())
}
