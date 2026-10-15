//! Reference policies for harness-core.
//!
//! - [`Chat`]: request/response. Calls the model, dispatches tool calls, and repeats until the
//!   model ends its turn.
//! - [`Service`]: inbox-driven. Idles until a peer delivers a message, runs an inner policy such as
//!   `Chat` to answer it, replies if the sender asked for a reply, then waits again.
//! - [`Collaborative`]: inbox-driven worker for multi-agent conversations. Works continuously,
//!   folding delivered messages into history as they arrive.
//! - [`StructuredOutput`]: like `Chat`, but the final reply must be a JSON value of a given type; a
//!   reply that is not is sent back to the model with the reason.
//!
//! [`Chat`], [`StructuredOutput`] and [`Collaborative`] each take a [`Turns`], which says how they
//! step the model, and read each model reply with a [`TurnLoop`]: [`Session::step`] has already
//! answered any tool uses in it, whatever the stop reason. Then `Refusal` and `Other` fail with
//! [`Error::UnexpectedStop`]; `MaxTokens` fails the same way or continues, as
//! [`Turns::on_max_tokens`] says; a reply with tool uses continues so the model sees their results;
//! `Pause` calls the model again to resume; `EndTurn` and `StopSequence` end the turn; and a
//! `ToolUse` stop with no tool uses fails. [`Collaborative::exit_on_tool`] can finish on a
//! successful terminal tool before interpreting the stop reason. An interrupt
//! ([`Error::Interrupted`]) fails [`Chat`] and [`StructuredOutput`], and sends [`Service`] and
//! [`Collaborative`] back to waiting for a delivery. Each reads the history it is spawned or
//! resumed with through [`start`] first: instructions alone are not input, a finished answer is not
//! asked again, and, except in [`Service`], a reply that stopped short fails again. Work an
//! interrupt ended is not run again: resumed with no new input, [`Chat`] and [`StructuredOutput`]
//! fail with [`Error::Interrupted`] again, and [`Service`] and [`Collaborative`] wait for a
//! delivery. Custom policies can reuse [`run_until_end_turn`], [`TurnLoop`], and [`start`].
//!
//! [`Session::step`]: harness_core::Session::step
//! [`Error::UnexpectedStop`]: harness_core::Error::UnexpectedStop
//! [`Error::Interrupted`]: harness_core::Error::Interrupted

mod chat;
mod collaborative;
mod delivery;
mod service;
mod structured;
mod turns;

pub use chat::Chat;
pub use collaborative::Collaborative;
pub(crate) use delivery::DeliveryContent;
pub use service::Service;
pub use service::Serving;
pub use structured::REJECTED_PROMPT;
pub use structured::SCHEMA_PROMPT;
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
