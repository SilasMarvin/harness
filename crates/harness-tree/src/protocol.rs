//! What tree services send each other. Every message is a content [`Block`] exchanged with
//! [`Cx::request`](harness_core::Cx::request) and [`Cx::reply`](harness_core::Cx::reply) between
//! service agents, so it crosses any transport that carries deliveries.
//!
//! | Request | Sent by | Answered with |
//! |---|---|---|
//! | [`SpawnChild`] | anyone holding a [`ChildLink`] | [`SpawnReply`] or [`Rejected`] |
//! | [`CancelChild`] | the parent's service | [`CancelReply`] or [`Rejected`] |
//! | [`ChildFinished`] | the child's service | [`FinishAck`] or [`Rejected`] |

use std::any::Any;

use harness_core::AgentId;
use harness_core::Block;
use harness_core::CancelCause;
use harness_core::Lineage;
use harness_core::Message;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// A child pre-allocated by the parent's service with
/// [`TreeNode::link_child`](crate::TreeNode::link_child). It is recorded before it is handed out,
/// so the parent's side can cancel the child whether or not the spawn request ever arrives. A link
/// spawns at most one agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildLink {
    /// The id the child will run under.
    pub child: AgentId,
    /// The child's ancestors, nearest first: the parent, then the parent's ancestors.
    pub lineage: Lineage,
    /// The tree service that owns the link. Only it may cancel the child.
    pub parent_service: AgentId,
    /// The tree service that spawns and hosts the child.
    pub child_service: AgentId,
}

/// How a remote child ended.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChildOutcome {
    /// The message the child's policy returned; `None` if it failed or never ran.
    pub message: Option<Message>,
    /// The child's error; `None` if it succeeded.
    pub error: Option<String>,
    /// Why the child was cancelled, as its `AgentFinished` records it; `None` if it was not.
    pub cancel_cause: Option<CancelCause>,
}

impl ChildOutcome {
    /// The outcome of a child that was cancelled before it ran, or while its runtime was down.
    pub fn cancelled() -> Self {
        Self {
            message: None,
            error: Some(harness_core::Error::Cancelled.to_string()),
            cancel_cause: Some(CancelCause::Cancelled),
        }
    }

    /// The outcome of a child that was never spawned because the spawn failed with `error`.
    pub fn not_spawned(error: impl Into<String>) -> Self {
        Self { message: None, error: Some(error.into()), cancel_cause: None }
    }
}

/// Spawn the child of `link` with `payload`, which the child's service hands to its factory.
/// Answered with [`SpawnReply`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpawnChild {
    /// The link the child is spawned for.
    pub link: ChildLink,
    /// Application data describing the child, interpreted by the child service's factory.
    pub payload: Value,
}

/// The answer to [`SpawnChild`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpawnReply {
    /// What the child's service did.
    pub outcome: SpawnOutcome,
}

/// What a child's service did with a [`SpawnChild`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnOutcome {
    /// The child was spawned, by this request or by an earlier one for the same link.
    Spawned,
    /// The link's owner cancelled the child before the request arrived; nothing was spawned.
    Cancelled,
    /// The link was already used; the child it spawned is untouched.
    Duplicate,
    /// Nothing was spawned, for the reason given.
    Failed {
        /// Why.
        reason: String,
    },
}

/// Cancel `child`. Accepted only from the service that owns the child's link. Answered with
/// [`CancelReply`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CancelChild {
    /// The child to cancel.
    pub child: AgentId,
}

/// The answer to an accepted [`CancelChild`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CancelReply {
    /// The state the cancel found the child in.
    pub outcome: CancelOutcome,
}

/// The state an accepted cancel found the child in.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    /// The child was running and is now cancelled. A [`ChildFinished`] follows when it stops.
    Cancelled,
    /// The child was not running: never spawned, or not resumed since its runtime restarted. It
    /// is refused if it is ever spawned or resumed through its service. Its own linked children
    /// are being cancelled.
    Tombstoned,
    /// The child had already finished. Its own linked children are being cancelled.
    Finished {
        /// How it ended.
        outcome: ChildOutcome,
    },
}

/// `child`, spawned from a link the recipient owns, has finished. Answered with [`FinishAck`].
///
/// While the child still has linked children of its own that a cancel could reach, it is sent
/// with `descendants_open`, and the recipient keeps sending cancels for the child so they reach
/// those descendants. It is sent again without `descendants_open` once they have all closed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChildFinished {
    /// The child.
    pub child: AgentId,
    /// How it ended.
    pub outcome: ChildOutcome,
    /// The child has linked children that have neither closed nor been asked to cancel.
    #[serde(default)]
    pub descendants_open: bool,
}

/// The answer to [`ChildFinished`]: the parent's service has recorded it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FinishAck {
    /// The child.
    pub child: AgentId,
}

/// A request the recipient refuses to act on: it is misaddressed, malformed, or sent by a service
/// that does not own the child.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rejected {
    /// Why.
    pub reason: String,
}

macro_rules! block {
    ($ty:ty, $name:literal) => {
        #[typetag::serde(name = $name)]
        impl Block for $ty {
            fn as_any(&self) -> &dyn Any {
                self
            }
            fn clone_box(&self) -> Box<dyn Block> {
                Box::new(self.clone())
            }
        }
    };
}

block!(SpawnChild, "harness_tree_spawn_child");
block!(SpawnReply, "harness_tree_spawn_reply");
block!(CancelChild, "harness_tree_cancel_child");
block!(CancelReply, "harness_tree_cancel_reply");
block!(ChildFinished, "harness_tree_child_finished");
block!(FinishAck, "harness_tree_finish_ack");
block!(Rejected, "harness_tree_rejected");
