//! Reference tools for harness-core: [`ReadFileTool`], [`EditFileTool`], [`BashTool`], and
//! [`TaskTool`]. Every tool runs unconfined, with the authority of the host process; confining
//! them is the caller's job. Cancellation arrives through the call's `Cx`.

pub mod bash;
pub mod edit_file;
pub mod error;
pub mod read_file;
pub mod sub_agent;

pub use bash::BashTool;
pub use edit_file::EditFileTool;
pub use error::ToolError;
pub use read_file::ReadFileTool;
pub use sub_agent::TaskTool;

#[cfg(unix)]
pub mod local;
