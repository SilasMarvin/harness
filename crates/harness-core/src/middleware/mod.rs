//! Middleware traits for the harness runtime.
//!
//! Two flavors, split by abstraction level:
//!
//! - [`in_loop`] — middleware for operations that run inside an agent's policy loop ([`ModelCall`],
//!   [`ToolCall`]). These receive a [`Cx`](crate::context::Cx) representing the current agent.
//! - [`boundary`] — middleware for operations at the edge of an agent's lifecycle ([`Spawn`]).
//!   These don't receive a `Cx` because there is no current agent at the boundary; the parent
//!   context is on the request instead.
//!
//! See each submodule for details.

pub mod boundary;
pub mod in_loop;

/// The shared foundation for both in-loop and boundary middleware.
/// Each operation type (e.g. [`ModelCall`], [`ToolCall`], [`Spawn`])
/// implements `Operation` to declare its input and output types.
pub trait Operation: Send + Sync + 'static {
    type In: Send + 'static;
    type Out: Send + 'static;
}

pub use boundary::BoundaryMiddleware;
pub use boundary::BoundaryNext;
pub use boundary::BoundaryTerminal;
pub use boundary::Spawn;
pub use boundary::SpawnReq;
pub use boundary::chained as boundary_chained;
pub use in_loop::InLoopMiddleware;
pub use in_loop::ModelCall;
pub use in_loop::Next;
pub use in_loop::Outcome;
pub use in_loop::Terminal;
pub use in_loop::ToolCall;
pub use in_loop::ToolInvoke;
pub use in_loop::ToolUseRef;
