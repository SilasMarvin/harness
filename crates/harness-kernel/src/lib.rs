#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
// Aeneas does not translate `mem::take` and `vec![x]`.
#![allow(clippy::mem_replace_with_default, clippy::vec_init_then_push)]

mod ids;
mod io;
mod kernel;
mod rules;
#[cfg(test)]
mod tests;

// Its specification of a journal is shared with the integration tests.
#[cfg(test)]
extern crate self as harness_kernel;

pub use ids::CallId;
pub use ids::DeliveryId;
pub use ids::Ticket;
pub use io::CallEnd;
pub use io::ContextEnd;
pub use io::Effect;
pub use io::Error;
pub use io::Input;
pub use io::Item;
pub use io::Outcome;
pub use io::Receive;
pub use io::Reply;
pub use io::Request;
pub use io::Reread;
pub use io::Source;
pub use io::Written;
pub use kernel::Phase;
pub use kernel::State;
pub use kernel::step;
pub use rules::Cause;
pub use rules::Checkpoint;
pub use rules::Entry;
pub use rules::History;
pub use rules::Invalid;
pub use rules::Message;
pub use rules::Role;
pub use rules::Rule;
pub use rules::replay;
