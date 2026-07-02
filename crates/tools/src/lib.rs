//! Reference tool implementations for the harness runtime.
//!
//! Each tool implements [`harness_core::Tool`] and matches the
//! semantics of the corresponding pi reference: same constants, same
//! error kinds, same atomicity guarantees, same byte/line caps. The
//! only adaptation is the trait surface — we expose
//! `Tool::call(input, cx)` instead of `Tool::call(args, id, cancel)`
//! because harness-core carries cancellation on the `Cx`.

pub mod bash;
pub mod edit_file;
pub mod error;
pub mod read_file;
pub mod sub_agent;

pub use bash::BashTool;
pub use edit_file::EditFileTool;
pub use error::ToolError;
pub use read_file::ReadFileTool;
pub use sub_agent::task_tool;
