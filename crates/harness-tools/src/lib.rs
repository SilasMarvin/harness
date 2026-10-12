//! Reference file, shell, and task tools, configured and registered by the caller, and
//! [`JsonTool`] for tools written as typed async functions.
//! Tools run unconfined with the host process's authority.
//! See [`WriteFileTool`] for file replacement behavior and platform requirements.

pub mod bash;
pub mod edit_file;
pub mod error;
pub mod json;
pub mod read_file;
pub mod sub_agent;
pub mod write_file;

pub use bash::BashOptions;
pub use bash::BashTool;
pub use edit_file::EditFileTool;
pub use error::ToolError;
pub use filesystem::FileOptions;
pub use json::JsonTool;
pub use read_file::ReadFileOptions;
pub use read_file::ReadFileTool;
pub use sub_agent::TaskTool;
pub use write_file::WriteFileTool;

mod filesystem;
mod text_edits;
