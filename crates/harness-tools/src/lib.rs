//! Reference file, shell, and task tools. Tools run unconfined with the host's authority;
//! callers choose and register them explicitly. Literal paths may be absolute or relative to the
//! configured cwd; Windows drive-relative and root-relative paths are rejected.
//!
//! Edits and writes follow symlinks and replace files atomically. Unix owner, group, and mode
//! are preserved or replacement fails; ACLs and extended attributes are not copied. Other hard
//! links keep the old contents. Mutations are serialized within this process, not across external
//! writers. Cancellation is checked before replacement; blocking filesystem calls cannot stop.
//! Atomic visibility does not guarantee persistence across power loss.
//!
//! ```
//! use harness_tools::ReadFileOptions;
//! use harness_tools::ReadFileTool;
//! use harness_tools::WriteFileTool;
//!
//! let cwd = std::env::current_dir()?;
//! let read =
//!     ReadFileTool::with_options(&cwd, ReadFileOptions { max_lines: 500, ..Default::default() })?;
//! let write = WriteFileTool::new(&cwd)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod bash;
pub mod edit_file;
pub mod error;
pub mod read_file;
pub mod sub_agent;
pub mod write_file;

pub use bash::BashOptions;
pub use bash::BashTool;
pub use edit_file::EditFileTool;
pub use error::ToolError;
pub use filesystem::FileOptions;
pub use read_file::ReadFileOptions;
pub use read_file::ReadFileTool;
pub use sub_agent::TaskTool;
pub use write_file::WriteFileTool;

mod filesystem;
mod text_edits;
