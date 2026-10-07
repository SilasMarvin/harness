//! Reference tools for harness-core: [`ReadFileTool`], [`EditFileTool`], [`WriteFileTool`],
//! [`BashTool`], and [`TaskTool`]. Every tool runs unconfined, with the authority of the host
//! process; confining them is the caller's job. Cancellation arrives through the call's `Cx`.

pub mod bash;
pub mod edit_file;
pub mod error;
pub mod read_file;
pub mod sub_agent;
pub mod write_file;

pub use bash::BashTool;
pub use edit_file::EditFileTool;
pub use error::ToolError;
pub use local::BashOptions;
pub use local::FileOptions;
pub use local::ImageOptions;
pub use local::OutputLimits;
pub use local::ReadFileOptions;
pub use read_file::ReadFileTool;
pub use sub_agent::TaskTool;
pub use write_file::WriteFileTool;

mod local;
