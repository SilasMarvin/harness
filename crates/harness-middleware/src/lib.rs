//! Reference middleware for harness-core. Nothing here is installed by default: layer what you
//! want onto an agent or the runtime with `layer_spawn`, `layer_model`, `layer_tool`, or
//! `layer_context`.
//!
//! Every middleware is constructed by value; wrap it in an `Arc` to layer it, and share that `Arc`
//! wherever one instance should serve several chains or agents.

mod approval;
mod budget;
mod cache;
mod lower_blocks;
mod rag;
mod retry;
mod schema;
mod summarize;

pub use approval::Approval;
pub use approval::Approver;
pub use approval::Decision;
pub use budget::Budget;
pub use budget::TurnLimit;
pub use cache::Cache;
pub use lower_blocks::LowerBlocks;
pub use rag::Rag;
pub use rag::Retriever;
pub use retry::Retry;
pub use schema::SchemaValidation;
pub use summarize::Summarize;
pub use summarize::estimate_tokens;
