//! Reference policies for harness-core: the Chat, StructuredOutput, Service and Collaborative
//! control loops.
//!
//! - [`Chat`]: request/response. Calls the model, dispatches tool calls, and repeats until the
//!   model answers.
//! - [`StructuredOutput`]: like `Chat`, but the final reply must be a JSON value of a given type; a
//!   reply that is not is sent back to the model with the reason.
//! - [`Service`]: inbox-driven. Waits for a delivery, runs an inner policy such as `Chat` to answer
//!   it, replies if the sender asked for a reply, then waits again.
//! - [`Collaborative`]: inbox-driven worker for multi-agent conversations. Works continuously,
//!   folding deliveries into its history as they arrive.
//!
//! [`Chat`], [`StructuredOutput`] and [`Collaborative`] each take a [`Turns`], which says how they
//! step the model, and read each step with a [`TurnLoop`]; [`TurnLoop::next_action`] says what
//! each stop reason does. Each policy reads the history it is spawned or resumed with through
//! [`start`] first, so instructions alone are not input and a finished answer is not asked again.
//! An interrupt ([`Error::Interrupted`]) affects them as follows; each policy's own documentation
//! has the details.
//!
//! | Policy | Interrupted | Resumed after an interrupt, with no new input |
//! |---|---|---|
//! | [`Chat`] | fails with `Interrupted` | fails with `Interrupted` again, without calling the model |
//! | [`StructuredOutput`] | fails with `Interrupted` | fails with `Interrupted` again, without calling the model |
//! | [`Service`] | answers the request it was serving with an error reply, then waits for a delivery | waits for a delivery |
//! | [`Collaborative`] | waits for a delivery | waits for a delivery |
//!
//! [`Service`] and [`Collaborative`] record a [`Served`] each time they end the work deliveries
//! brought, naming those deliveries and how it ended.
//!
//! Custom policies can reuse [`run_until_end_turn`], [`TurnLoop`], [`start`] and
//! [`leave_out_refused`].
//!
//! [`Error::Interrupted`]: harness_core::Error::Interrupted

mod chat;
mod collaborative;
mod delivery;
mod refused;
mod serve;
mod service;
mod structured;
mod turns;

pub use chat::Chat;
pub use collaborative::Collaborative;
pub(crate) use delivery::DeliveryMessage;
pub use refused::Notice;
pub use refused::OnRefused;
pub use refused::leave_out_refused;
pub use serve::ServeEnd;
pub use serve::Served;
pub use serve::Serving;
pub use service::Service;
pub use structured::REJECTED_PROMPT;
pub use structured::SCHEMA_INSTRUCTIONS;
pub use structured::StructuredOutput;
pub use turns::Action;
pub use turns::CONTINUE_PROMPT;
pub use turns::OnMaxTokens;
pub use turns::Start;
pub use turns::TurnLoop;
pub use turns::Turns;
pub(crate) use turns::needs_prompt;
pub use turns::run_until_end_turn;
pub use turns::start;
