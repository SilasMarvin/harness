//! Reference tools for harness-core: [`ReadFileTool`], [`EditFileTool`], [`WriteFileTool`],
//! [`BashTool`], and [`TaskTool`]. Every tool runs unconfined, with the authority of the host
//! process; confining them is the caller's job. Cancellation arrives through the call's `Cx`.
//!
//! File paths are literal, absolute or relative to the working directory passed at construction.
//! Windows drive-relative and root-relative paths are rejected; use a full absolute path or an
//! ordinary relative path. No tools are registered automatically. Files must be regular UTF-8 text;
//! image processing belongs in a caller-supplied tool. Writes and edits are serialized within this
//! process and replace files atomically, following existing symlinks. Replacement preserves
//! permissions, but changes the inode and does not preserve ownership, ACLs, or extended
//! attributes. Filesystem calls already in progress cannot be interrupted; cancellation is checked
//! before committing a replacement. External writers are not coordinated. Atomic visibility does
//! not promise persistence across power loss. New files have owner-only permissions on Unix.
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
