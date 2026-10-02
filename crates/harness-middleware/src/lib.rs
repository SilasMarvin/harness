//! Reference middleware for harness-core. Nothing here is installed by default: layer what you
//! want onto an agent or the runtime with `layer_spawn`, `layer_model`, `layer_tool`, or
//! `layer_context`.
//!
//! Every middleware is constructed by value; wrap it in an `Arc` to layer it, and share that `Arc`
//! wherever one instance should serve several chains or agents.

pub mod approval;
pub mod budget;
pub mod cache;
pub mod compact;
pub mod lower_blocks;
pub mod rag;
pub mod retry;
pub mod schema;
pub mod summarize;
pub mod validate_output;

pub use approval::Approval;
pub use approval::Approver;
pub use budget::Budget;
pub use budget::TurnLimit;
pub use cache::Cache;
pub use compact::Compact;
pub use lower_blocks::LowerBlocks;
pub use rag::Rag;
pub use rag::Retriever;
pub use retry::Retry;
pub use schema::SchemaValidation;
pub use summarize::Summarize;
pub use summarize::estimate_text_tokens;
pub use validate_output::OutputValidator;
pub use validate_output::ValidateOutput;
