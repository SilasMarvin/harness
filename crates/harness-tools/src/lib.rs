//! Reference file, shell, and task tools, configured and registered by the caller.
//! Tools run unconfined with the host process's authority.
//! See [`WriteFileTool`] for file replacement behavior and platform requirements.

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
pub use text_edits::Edit;
pub use write_file::WriteFileTool;

mod filesystem;
mod text_edits;

/// `schema` with the keywords of `refinement` set on its property `name`, for constraints only a
/// configured tool knows.
fn refine(
    mut schema: serde_json::Value,
    name: &str,
    refinement: serde_json::Value,
) -> serde_json::Value {
    if let (Some(property), Some(refinement)) =
        (schema["properties"][name].as_object_mut(), refinement.as_object())
    {
        property.extend(refinement.clone());
    }
    schema
}
