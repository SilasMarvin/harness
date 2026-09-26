//! Agent trees across runtimes, built on harness-core's lineage, `under`, and `Cx::record`.
//!
//! Each runtime runs one [`TreeNode`]: a service agent with a stable id, configured by the user,
//! that never calls a model. Services talk to each other with the request/reply blocks in
//! [`protocol`]; worker agents' inboxes never see that traffic. Each service keeps its bookkeeping
//! as durable [`events`] in its own journal stream, so no journal is shared between runtimes.
//!
//! - **Linking.** A parent in runtime A calls [`TreeNode::link_child`], which records
//!   [`ChildLinked`] and returns a serializable [`ChildLink`]. [`TreeNode::spawn`] (or
//!   [`TreeNode::spawn_remote`], which does both) asks runtime B's service to spawn the child with
//!   the parent's lineage, under a cancel scope B's service holds. The link names B's service, so a
//!   cancel issued before the spawn request arrives still has somewhere to go.
//! - **Cancelling.** A watcher on A waits on the parent's cancel token. On a cancel (not a
//!   shutdown) it records [`CancelRequested`] and asks each child's service to cancel, retrying
//!   with backoff until answered and emitting [`CancelUndelivered`] while it fails. B accepts a
//!   cancel only from the service that owns the link; a cancel for a child that is not running
//!   leaves a tombstone for its sender, which refuses a later spawn of a link that sender owns. A
//!   cancelled child's own remote children are cancelled in turn by B, whether the child is
//!   running, finished, or not running since B restarted.
//! - **Detaching.** When a child finishes, B reports it to A, which records [`ChildDetached`] and
//!   wakes whoever [waits](TreeNode::wait) for it. A child that finished with open links of its own
//!   is recorded as [`ChildReturned`] instead, and its link stays open until they close, so a later
//!   cancel still reaches its descendants. A parent that finishes normally leaves its children
//!   running.
//! - **Recovery.** A restarted service resumes its own agent, replays its stream, sends
//!   unacknowledged cancels again, and cancels the children of parents whose last run was
//!   cancelled. The [`TreeLayer`] makes any parent resumed with open links watch them again.
//!
//! Nothing is promised during a partition: cancels land once the child's runtime is reachable.
//! A request that gets no answer in time fails with
//! [`Error::Unreachable`](harness_core::Error::Unreachable). A service whose journal write fails
//! stops, and the failure is returned by later calls.
//!
//! [`RemoteTask`] is a tool that delegates a prompt to a remote child and returns its reply.

#![warn(missing_docs)]

mod child;
pub mod events;
mod layer;
mod node;
mod parent;
pub mod protocol;
mod service;
mod state;
mod task;

pub use events::CancelAcked;
pub use events::CancelRequested;
pub use events::CancelUndelivered;
pub use events::ChildCancelled;
pub use events::ChildDetached;
pub use events::ChildLinked;
pub use events::ChildNotSpawned;
pub use events::ChildReturned;
pub use events::ChildSpawned;
pub use events::FinishReported;
pub use layer::TreeLayer;
pub use node::ChildFactory;
pub use node::ChildSpec;
pub use node::RemoteChild;
pub use node::Retry;
pub use node::TreeConfig;
pub use node::TreeNode;
pub use protocol::ChildLink;
pub use protocol::ChildOutcome;
pub use task::RemoteTask;
