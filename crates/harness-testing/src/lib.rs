//! Test support for code built on harness-core: a scripted provider, an in-memory journal, test
//! tools and subscription helpers.
//!
//! - [`ScriptedProvider`]: replays scripted model responses, from one script or one per key of the
//!   request, and records every request it receives.
//! - [`PreservedThinking`]: signs its reasoning over all that came before it, and refuses a request
//!   in which that has changed.
//! - [`EchoTool`]: a tool with a required-field schema that echoes its input.
//! - [`MemoryJournal`]: an in-memory journal that can be told to fail.
//! - [`check_journal`] and [`check_journal_read`]: check that a journal, yours included, does what
//!   core's [`Journal`](harness_core::Journal) and [`JournalRead`](harness_core::JournalRead)
//!   promise.
//! - [`check_power_loss`]: checks that a journal loses nothing it acknowledged when the power
//!   fails.
//! - [`check_tool_pairing`]: checks that a history is valid provider input with respect to tools.
//! - [`transcript`]: every message journaled for an agent, ignoring context checkpoints.
//! - [`drain_events`]: collects a subscription's events until a number of agents have finished.
//! - [`serve_once`]: a one-request HTTP server that captures the request, for exercising providers.

mod conformance;
mod helpers;
mod journal;
mod power_loss;
mod preserved;
mod provider;
mod tools;

pub use conformance::JournalStore;
pub use conformance::check_journal;
pub use conformance::check_journal_read;
pub use helpers::check_tool_pairing;
pub use helpers::drain_events;
pub use helpers::serve_once;
pub use helpers::transcript;
pub use journal::MemoryJournal;
pub use power_loss::check_power_loss;
pub use preserved::PreservedThinking;
pub use provider::ScriptedProvider;
pub use provider::Step;
pub use tools::EchoInput;
pub use tools::EchoTool;
