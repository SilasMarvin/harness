//! Reference tools for harness-core: reading, writing and editing files, running bash, and
//! delegating to sub-agents.
//!
//! | Type | The model calls it | What it does |
//! |---|---|---|
//! | [`ReadFileTool`] | `read_file` | Reads a text file, or a range of its lines. |
//! | [`WriteFileTool`] | `write_file` | Creates or replaces a file. |
//! | [`EditTool`] | `edit` | Replaces exact text in a file, several edits at once. |
//! | [`BashTool`] | `bash` | Runs a command with `bash -c`. |
//! | [`TaskTool`] | the name it is built with | Runs a sub-agent on a task and returns its reply. |
//!
//! The caller configures each tool and registers it with
//! [`Agent::tool`](harness_core::Agent::tool). Every tool runs unconfined, with the host process's
//! authority. [`WriteFileTool`] says how a file is replaced and what each platform requires.
//!
//! A failed call reaches the model as its error result. A failure the model can act on, such as a
//! missing file, is a JSON object whose `kind` names it, such as
//! `{"kind":"file_not_found","path":"/tmp/x"}`; any other failure is a message. A cancelled call
//! returns [`ToolError::Cancelled`](harness_core::ToolError::Cancelled).

mod bash;
mod diff;
mod edit_file;
mod error;
mod filesystem;
mod read_file;
mod task;
mod text_edits;
mod write_file;

pub use bash::BashInput;
pub use bash::BashOptions;
pub use bash::BashOutput;
pub use bash::BashTool;
pub use diff::unified_diff;
pub use edit_file::EditInput;
pub use edit_file::EditOutput;
pub use edit_file::EditTool;
pub use error::BuildError;
pub use filesystem::FileOptions;
pub use filesystem::resolve_path;
pub use read_file::ReadFileInput;
pub use read_file::ReadFileOptions;
pub use read_file::ReadFileTool;
pub use task::TaskInput;
pub use task::TaskOutput;
pub use task::TaskTool;
pub use text_edits::Edit;
pub use text_edits::apply_edits;
pub use write_file::WriteFileInput;
pub use write_file::WriteFileOutput;
pub use write_file::WriteFileTool;

/// `bytes` as a model reads it: whole MiB or KiB where exact, else a byte count.
fn byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    match bytes {
        b if b >= MIB && b % MIB == 0 => format!("{} MiB", b / MIB),
        b if b >= KIB && b % KIB == 0 => format!("{} KiB", b / KIB),
        1 => "1 byte".into(),
        b => format!("{b} bytes"),
    }
}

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
