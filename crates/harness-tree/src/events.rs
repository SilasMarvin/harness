//! The tree's bookkeeping. Every durable event here belongs to a tree service agent and is
//! recorded in that service's stream with [`Cx::record`](harness_core::Cx::record); a restarted
//! service replays them to rebuild its state.
//!
//! On the parent's side: [`ChildLinked`], [`CancelRequested`], [`CancelAcked`], [`ChildReturned`],
//! [`ChildDetached`]. On the child's side: [`ChildSpawned`], [`ChildNotSpawned`],
//! [`ChildCancelled`], [`FinishReported`].

use std::any::Any;

use harness_core::AgentId;
use harness_core::Event;
use serde::Deserialize;
use serde::Serialize;

use crate::protocol::ChildOutcome;

/// Durable, parent's side: `parent` was linked to `child`, to be spawned by `child_service`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChildLinked {
    /// The service that owns the link.
    pub agent: AgentId,
    /// The parent agent.
    pub parent: AgentId,
    /// The linked child.
    pub child: AgentId,
    /// The service that spawns the child.
    pub child_service: AgentId,
}

/// Durable, parent's side: `parent` was cancelled, so each of `children` is to be cancelled.
/// Recorded before any cancel request is sent, and retried until each child's service answers.
#[derive(Debug, Serialize, Deserialize)]
pub struct CancelRequested {
    /// The service that owns the links.
    pub agent: AgentId,
    /// The cancelled parent.
    pub parent: AgentId,
    /// Its children still linked when it was cancelled.
    pub children: Vec<AgentId>,
}

/// Durable, parent's side: `child`'s service accepted the cancel while the child was running.
#[derive(Debug, Serialize, Deserialize)]
pub struct CancelAcked {
    /// The service that owns the link.
    pub agent: AgentId,
    /// The cancelled child.
    pub child: AgentId,
}

/// Durable, parent's side: the link to `child` is closed, because the child finished, was
/// cancelled before it ran, or could not be spawned.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChildDetached {
    /// The service that owned the link.
    pub agent: AgentId,
    /// The child.
    pub child: AgentId,
    /// How the child ended.
    pub outcome: ChildOutcome,
}

/// Durable, parent's side: `child` finished, but its own linked children are still open, so the
/// link stays open and a cancel of the parent is still sent for it.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChildReturned {
    /// The service that owns the link.
    pub agent: AgentId,
    /// The child.
    pub child: AgentId,
    /// How the child ended.
    pub outcome: ChildOutcome,
}

/// Durable, child's side: this service is spawning `child` for a link owned by `parent_service`.
/// Recorded before the spawn; if the child's journal holds no `AgentSpawned` when the service
/// restarts, the child never ran and is forgotten with [`ChildNotSpawned`].
#[derive(Debug, Serialize, Deserialize)]
pub struct ChildSpawned {
    /// The service hosting the child.
    pub agent: AgentId,
    /// The child.
    pub child: AgentId,
    /// The child's parent agent.
    pub parent: Option<AgentId>,
    /// The service that owns the child's link.
    pub parent_service: AgentId,
}

/// Durable, child's side: the spawn of `child` recorded by [`ChildSpawned`] failed or never ran, so
/// the service does not host it.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChildNotSpawned {
    /// The service that tried to spawn the child.
    pub agent: AgentId,
    /// The child.
    pub child: AgentId,
}

/// Durable, child's side: `by` cancelled `child`. The child is refused if it is later spawned for
/// a link `by` owns, or resumed through this service while `by` owns its link.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChildCancelled {
    /// The service that accepted the cancel.
    pub agent: AgentId,
    /// The cancelled child.
    pub child: AgentId,
    /// The service that sent the cancel.
    pub by: AgentId,
}

/// Durable, child's side: the parent's service acknowledged that `child` finished.
#[derive(Debug, Serialize, Deserialize)]
pub struct FinishReported {
    /// The service hosting the child.
    pub agent: AgentId,
    /// The child.
    pub child: AgentId,
    /// It was reported with open descendants, so a later report closes the link.
    #[serde(default)]
    pub descendants_open: bool,
}

/// Telemetry, parent's side: a cancel request for `child` has failed `attempts` times in a row,
/// the last time with `error`. Retrying continues unless the child's service rejected it.
#[derive(Debug, Serialize, Deserialize)]
pub struct CancelUndelivered {
    /// The service sending the cancel.
    pub agent: AgentId,
    /// The cancelled parent.
    pub parent: AgentId,
    /// The child the cancel is for.
    pub child: AgentId,
    /// The service the cancel is sent to.
    pub child_service: AgentId,
    /// Consecutive failed attempts so far.
    pub attempts: u32,
    /// The last failure.
    pub error: String,
    /// The child's service rejected the cancel, so it is not retried.
    pub rejected: bool,
}

macro_rules! event {
    ($ty:ty, $name:literal, durable = $durable:literal) => {
        #[typetag::serde(name = $name)]
        impl Event for $ty {
            fn agent(&self) -> Option<AgentId> {
                Some(self.agent)
            }
            fn durable(&self) -> bool {
                $durable
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
    };
}

event!(ChildLinked, "harness_tree_child_linked", durable = true);
event!(CancelRequested, "harness_tree_cancel_requested", durable = true);
event!(CancelAcked, "harness_tree_cancel_acked", durable = true);
event!(ChildDetached, "harness_tree_child_detached", durable = true);
event!(ChildReturned, "harness_tree_child_returned", durable = true);
event!(ChildSpawned, "harness_tree_child_spawned", durable = true);
event!(ChildNotSpawned, "harness_tree_child_not_spawned", durable = true);
event!(ChildCancelled, "harness_tree_child_cancelled", durable = true);
event!(FinishReported, "harness_tree_finish_reported", durable = true);
event!(CancelUndelivered, "harness_tree_cancel_undelivered", durable = false);
