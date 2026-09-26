//! The parent's side: watching parents for a cancel, delivering it to their children's services,
//! and closing links when children finish.

use std::sync::Arc;

use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Cx;
use harness_core::Result;
use tokio_util::sync::CancellationToken;

use crate::child::Answer;
use crate::events::CancelAcked;
use crate::events::CancelRequested;
use crate::events::CancelUndelivered;
use crate::events::ChildDetached;
use crate::events::ChildReturned;
use crate::node::Shared;
use crate::node::last_finish;
use crate::node::rejection;
use crate::node::reply_as;
use crate::protocol::CancelChild;
use crate::protocol::CancelOutcome;
use crate::protocol::CancelReply;
use crate::protocol::ChildFinished;
use crate::protocol::ChildOutcome;
use crate::protocol::FinishAck;
use crate::protocol::Rejected;
use crate::state::CancelProgress;

impl Shared {
    /// Watch the agent `cx` belongs to until it is cancelled or has no watched links, replacing
    /// any watcher from an earlier run. Does nothing if it has no watched links.
    pub(crate) fn watch(self: &Arc<Self>, cx: &Cx) {
        let parent = cx.agent_id();
        let stop = CancellationToken::new();
        {
            let mut state = self.state.lock();
            if !state.has_watched(parent) {
                return;
            }
            if let Some(previous) = state.watchers.insert(parent, stop.clone()) {
                previous.cancel();
            }
        }
        let shared = self.clone();
        let cx = cx.clone();
        tokio::spawn(async move {
            let cancelled = cx.cancel_token();
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = shared.stopped.cancelled() => return,
                _ = cancelled.cancelled() => {}
            }
            if cx.cancel_cause() != Some(CancelCause::ShutDown) {
                // A failed record has already failed the service.
                let _ = shared.fan_out(parent).await;
            }
        });
    }

    /// Record a cancel of every watched child of `parent`, then deliver each. Fails only if the
    /// record fails, which fails the service.
    pub(crate) async fn fan_out(self: &Arc<Self>, parent: AgentId) -> Result<()> {
        let children: Vec<AgentId> = {
            let mut state = self.state.lock();
            if let Some(watcher) = state.watchers.remove(&parent) {
                watcher.cancel();
            }
            state
                .links
                .iter_mut()
                .filter(|(_, l)| l.parent == parent && l.watched())
                .map(|(child, l)| {
                    l.cancel = CancelProgress::Requested;
                    *child
                })
                .collect()
        };
        if children.is_empty() {
            return Ok(());
        }
        let requested = CancelRequested { agent: self.service, parent, children: children.clone() };
        self.record(requested).await?;
        for child in children {
            let shared = self.clone();
            tokio::spawn(async move { shared.deliver_cancel(child).await });
        }
        self.descendants_changed(parent);
        Ok(())
    }

    /// Send a cancel for `child` to its service until the service answers it, the child
    /// detaches, or this service stops.
    async fn deliver_cancel(self: Arc<Self>, child: AgentId) {
        let mut delay = self.retry.initial_backoff;
        let mut attempts = 0;
        loop {
            let (parent, child_service) = {
                let state = self.state.lock();
                match state.links.get(&child) {
                    Some(l) if !l.detached && l.cancel == CancelProgress::Requested => {
                        (l.parent, l.child_service)
                    }
                    _ => return,
                }
            };
            let error = match self.request(child_service, CancelChild { child }).await {
                Ok(reply) => match reply_as::<CancelReply>(&reply) {
                    Some(CancelReply { outcome }) => {
                        // A failed record has already failed the service.
                        let _ = self.cancel_answered(child, outcome).await;
                        return;
                    }
                    None if reply_as::<Rejected>(&reply).is_some() => {
                        let _ = self.emit(CancelUndelivered {
                            agent: self.service,
                            parent,
                            child,
                            child_service,
                            attempts: attempts + 1,
                            error: rejection(&reply),
                            rejected: true,
                        });
                        return;
                    }
                    None => rejection(&reply),
                },
                Err(_) if self.stopped.is_cancelled() => return,
                Err(e) => e.to_string(),
            };
            attempts += 1;
            let undelivered = CancelUndelivered {
                agent: self.service,
                parent,
                child,
                child_service,
                attempts,
                error,
                rejected: false,
            };
            if attempts % self.retry.undelivered_after.max(1) == 0
                && self.emit(undelivered).is_err()
            {
                return;
            }
            if !self.backoff(&mut delay).await {
                return;
            }
        }
    }

    async fn cancel_answered(
        self: &Arc<Self>,
        child: AgentId,
        outcome: CancelOutcome,
    ) -> Result<()> {
        match outcome {
            CancelOutcome::Cancelled => {
                self.record(CancelAcked { agent: self.service, child }).await?;
                if let Some(link) = self.state.lock().links.get_mut(&child) {
                    link.cancel = CancelProgress::Acked;
                }
                Ok(())
            }
            CancelOutcome::Tombstoned => self.detach(child, ChildOutcome::cancelled()).await,
            CancelOutcome::Finished { outcome } => self.detach(child, outcome).await,
        }
    }

    /// Close the link to `child`: record how it ended, wake its waiters, and stop its parent's
    /// watcher if that was the parent's last watched link. Does nothing if it is already closed.
    pub(crate) async fn detach(
        self: &Arc<Self>,
        child: AgentId,
        outcome: ChildOutcome,
    ) -> Result<()> {
        {
            let mut state = self.state.lock();
            match state.links.get_mut(&child) {
                Some(link) if !link.detached => link.detached = true,
                _ => return Ok(()),
            }
        }
        let detached = ChildDetached { agent: self.service, child, outcome: outcome.clone() };
        self.record(detached).await?;
        let parent = {
            let mut state = self.state.lock();
            let Some(link) = state.links.get_mut(&child) else { return Ok(()) };
            let parent = link.parent;
            if link.outcome.is_none() {
                link.outcome = Some(outcome.clone());
                for waiter in state.waiters.remove(&child).unwrap_or_default() {
                    let _ = waiter.send(outcome.clone());
                }
            }
            if !state.has_watched(parent) {
                if let Some(watcher) = state.watchers.remove(&parent) {
                    watcher.cancel();
                }
            }
            parent
        };
        self.descendants_changed(parent);
        Ok(())
    }

    /// Record that `child` finished with descendants still open and wake its waiters. The link
    /// stays open, so a cancel of the parent still reaches those descendants.
    async fn returned(self: &Arc<Self>, child: AgentId, outcome: ChildOutcome) -> Result<()> {
        let known = self.state.lock().links.get(&child).is_none_or(|l| l.outcome.is_some());
        if known {
            return Ok(());
        }
        let returned = ChildReturned { agent: self.service, child, outcome: outcome.clone() };
        self.record(returned).await?;
        let mut state = self.state.lock();
        if let Some(link) = state.links.get_mut(&child) {
            link.outcome = Some(outcome.clone());
        }
        for waiter in state.waiters.remove(&child).unwrap_or_default() {
            let _ = waiter.send(outcome.clone());
        }
        Ok(())
    }

    /// `from` reports that `child` finished. Only the child's own service may. While the child
    /// has open descendants its link stays open; otherwise it closes.
    pub(crate) async fn on_child_finished(
        self: &Arc<Self>,
        from: Option<AgentId>,
        finished: ChildFinished,
    ) -> Answer<FinishAck> {
        let ChildFinished { child, outcome, descendants_open } = finished;
        let child_service = self.state.lock().links.get(&child).map(|l| l.child_service);
        match child_service {
            None => {
                return Ok(Err(Rejected {
                    reason: format!("tree service {} never linked child {child}", self.service),
                }));
            }
            Some(expected) if from != Some(expected) => {
                return Ok(Err(Rejected {
                    reason: format!("child {child} is hosted by {expected}, not {from:?}"),
                }));
            }
            Some(_) => {}
        }
        if descendants_open {
            self.returned(child, outcome).await?;
        } else {
            self.detach(child, outcome).await?;
        }
        Ok(Ok(FinishAck { child }))
    }

    /// Resend cancels that were requested but not acknowledged, and cancel the watched children
    /// of parents whose last run was cancelled.
    pub(crate) async fn recover_parents(self: &Arc<Self>) -> Result<()> {
        let (pending, watched_parents) = {
            let state = self.state.lock();
            let pending: Vec<AgentId> = state
                .links
                .iter()
                .filter(|(_, l)| !l.detached && l.cancel == CancelProgress::Requested)
                .map(|(child, _)| *child)
                .collect();
            let mut parents: Vec<AgentId> =
                state.links.values().filter(|l| l.watched()).map(|l| l.parent).collect();
            parents.sort();
            parents.dedup();
            (pending, parents)
        };
        for child in pending {
            let shared = self.clone();
            tokio::spawn(async move { shared.deliver_cancel(child).await });
        }
        for parent in watched_parents {
            let records = self.load(parent).await?;
            let cause = last_finish(&records).and_then(|f| f.cancel_cause);
            if cause == Some(CancelCause::Cancelled) {
                self.fan_out(parent).await?;
            }
        }
        Ok(())
    }
}
