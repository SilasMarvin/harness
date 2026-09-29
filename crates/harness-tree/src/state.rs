//! A tree service's in-memory state, rebuilt on restart by replaying its durable events.

use std::collections::HashMap;
use std::collections::HashSet;

use harness_core::AgentId;
use harness_core::CancelScope;
use harness_core::Record;
use indexmap::IndexMap;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::events::CancelAcked;
use crate::events::CancelRequested;
use crate::events::ChildCancelled;
use crate::events::ChildDetached;
use crate::events::ChildLinked;
use crate::events::ChildNotSpawned;
use crate::events::ChildReturned;
use crate::events::ChildSpawned;
use crate::events::FinishReported;
use crate::protocol::ChildOutcome;

/// `links` and `hosted` iterate in the order their entries were recorded, so the work a service
/// starts from them (cancel fan-out, recovery) happens in the same order on every run.
#[derive(Default)]
pub(crate) struct State {
    /// Children this service linked, as the parent's side.
    pub(crate) links: IndexMap<AgentId, Link>,
    /// The running watcher of each parent with open links, stopped by cancelling its token.
    pub(crate) watchers: HashMap<AgentId, CancellationToken>,
    /// Callers waiting for a linked child to detach.
    pub(crate) waiters: HashMap<AgentId, Vec<oneshot::Sender<ChildOutcome>>>,
    /// Children this service spawned, as the child's side.
    pub(crate) hosted: IndexMap<AgentId, Hosted>,
    /// Accepted cancels, as (child, service that sent the cancel).
    pub(crate) cancelled: HashSet<(AgentId, AgentId)>,
}

pub(crate) struct Link {
    pub(crate) parent: AgentId,
    pub(crate) child_service: AgentId,
    pub(crate) cancel: CancelProgress,
    /// Set when detaching begins, so the link is closed at most once.
    pub(crate) detached: bool,
    /// How the child ended, once that is recorded. A child that returned with open descendants
    /// has an outcome but is not detached.
    pub(crate) outcome: Option<ChildOutcome>,
}

impl Link {
    /// Still linked and not yet asked to cancel: what a parent's cancel fans out to.
    pub(crate) fn watched(&self) -> bool {
        !self.detached && self.cancel == CancelProgress::None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelProgress {
    None,
    Requested,
    Acked,
}

pub(crate) struct Hosted {
    pub(crate) parent_service: AgentId,
    /// The scope the child runs under while it runs in this runtime.
    pub(crate) scope: Option<CancelScope>,
    /// How the child ended, once it has finished in this runtime.
    pub(crate) outcome: Option<ChildOutcome>,
    /// What the parent's service last acknowledged: `Some(true)` that the child finished with
    /// open descendants, `Some(false)` that its link can close.
    pub(crate) reported: Option<bool>,
    /// A task is reporting the child's finish.
    pub(crate) reporting: bool,
}

impl Hosted {
    pub(crate) fn new(parent_service: AgentId) -> Self {
        Self { parent_service, scope: None, outcome: None, reported: None, reporting: false }
    }
}

impl State {
    /// The state recorded by the service's own journal records.
    pub(crate) fn replay(records: &[Record]) -> Self {
        let mut state = Self::default();
        for record in records {
            let event = record.event.as_any();
            if let Some(e) = event.downcast_ref::<ChildLinked>() {
                state.links.insert(
                    e.child,
                    Link {
                        parent: e.parent,
                        child_service: e.child_service,
                        cancel: CancelProgress::None,
                        detached: false,
                        outcome: None,
                    },
                );
            } else if let Some(e) = event.downcast_ref::<CancelRequested>() {
                for child in &e.children {
                    if let Some(link) = state.links.get_mut(child) {
                        link.cancel = CancelProgress::Requested;
                    }
                }
            } else if let Some(e) = event.downcast_ref::<CancelAcked>() {
                if let Some(link) = state.links.get_mut(&e.child) {
                    link.cancel = CancelProgress::Acked;
                }
            } else if let Some(e) = event.downcast_ref::<ChildReturned>() {
                if let Some(link) = state.links.get_mut(&e.child) {
                    link.outcome.get_or_insert_with(|| e.outcome.clone());
                }
            } else if let Some(e) = event.downcast_ref::<ChildDetached>() {
                // The first outcome recorded is the one waiters were given.
                if let Some(link) = state.links.get_mut(&e.child) {
                    link.detached = true;
                    link.outcome.get_or_insert_with(|| e.outcome.clone());
                }
            } else if let Some(e) = event.downcast_ref::<ChildSpawned>() {
                state.hosted.insert(e.child, Hosted::new(e.parent_service));
            } else if let Some(e) = event.downcast_ref::<ChildNotSpawned>() {
                state.hosted.shift_remove(&e.child);
            } else if let Some(e) = event.downcast_ref::<ChildCancelled>() {
                state.cancelled.insert((e.child, e.by));
            } else if let Some(e) = event.downcast_ref::<FinishReported>() {
                if let Some(hosted) = state.hosted.get_mut(&e.child) {
                    hosted.reported = Some(e.descendants_open);
                }
            }
        }
        state
    }

    /// What replay rebuilds, as text in a fixed order: every link, every hosted child's owner and
    /// last acknowledged report, and every accepted cancel. Scopes, watchers, waiters, reports in
    /// progress and hosted children's outcomes are left out, because they come from running agents
    /// and tasks rather than from the service's stream.
    pub(crate) fn durable(&self) -> String {
        let mut lines = Vec::new();
        for (child, l) in &self.links {
            let outcome = l.outcome.as_ref().map(|o| serde_json::to_string(o).unwrap_or_default());
            lines.push(format!(
                "link {child} parent={} service={} cancel={:?} detached={} outcome={outcome:?}",
                l.parent, l.child_service, l.cancel, l.detached
            ));
        }
        for (child, h) in &self.hosted {
            lines.push(format!(
                "hosted {child} owner={} reported={:?}",
                h.parent_service, h.reported
            ));
        }
        for (child, by) in &self.cancelled {
            lines.push(format!("cancelled {child} by={by}"));
        }
        lines.sort();
        lines.join("\n")
    }

    /// Whether the link's owner cancelled the hosted `child`.
    pub(crate) fn cancelled_by_owner(&self, child: AgentId) -> bool {
        self.hosted.get(&child).is_some_and(|h| self.cancelled.contains(&(child, h.parent_service)))
    }

    /// Whether `parent` has a link that is neither detached nor asked to cancel.
    pub(crate) fn has_watched(&self, parent: AgentId) -> bool {
        self.links.values().any(|l| l.parent == parent && l.watched())
    }
}
