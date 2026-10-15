//! Reference middleware for harness-core. Nothing here is installed by default: layer what you
//! want onto an agent or the runtime with `layer_spawn`, `layer_model`, `layer_tool`, or
//! `layer_context`.
//!
//! Every middleware is constructed by value; wrap it in an `Arc` to layer it, and share that `Arc`
//! wherever one instance should serve several chains or agents.

mod budget;
mod lower_blocks;
mod retry;
mod schema;
mod summarize;
mod turn_limit;

pub use budget::Budget;
pub use lower_blocks::LowerBlocks;
pub use retry::Retry;
pub use schema::SchemaValidation;
pub use summarize::SUMMARY_INSTRUCTIONS;
pub use summarize::Summarize;
pub use summarize::SummarizeOptions;
pub use summarize::estimate_tokens;
pub use turn_limit::TurnLimit;
