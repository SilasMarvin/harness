//! Reference file, shell, and task tools. Tools run unconfined with the host's authority;
//! callers choose and register them explicitly. Literal paths may be absolute or relative to the
//! configured cwd; Windows drive-relative and root-relative paths are rejected.
//!
//! Edits and writes follow existing symlinks and replace regular files atomically. Existing
//! targets must permit a non-truncating write-open; Unix setuid/setgid targets are rejected.
//! Unix owner, group, and mode are preserved or replacement fails. Linux and macOS ACLs are
//! restored and verified, including removal of unintended inherited ACL entries. New files
//! retain their creation-time ACL and Unix mode (0600 subject to umask). Other hard links keep
//! the old contents. Extended attributes, security labels, and ACLs on other platforms are not
//! preserved. These tools are unsuitable where those attributes must survive replacement.
//!
//! Mutations are serialized within this process. External writers, directory changes and
//! account-name remapping are not coordinated; ACL operations and publication use paths.
//! Cancellation is checked before publication, and blocking filesystem calls cannot stop.
//! Before publication, ordinary failures leave the original intact; cleanup failures or process
//! termination may leave a temporary file. After publication success is returned without further
//! fallible work. The file is synced before replacement, but the parent directory is not synced:
//! atomic visibility does not promise persistence across power loss.
//!
//! On Linux, building requires the system `libacl` linker library (commonly `libacl1-dev` or
//! `libacl-devel`); deployed binaries require `libacl.so.1`. Default ACL bindings are bundled, so
//! bindgen and Clang are not required. macOS uses system ACL APIs. The exacl 0.13 build script
//! selects native linking by host OS; cross-compilation between macOS and Linux requires a
//! dependency workaround or upstream fix and is not covered by these native-platform checks.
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
