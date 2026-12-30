//! Create or replace UTF-8 files with an atomic rename.
use std::path::PathBuf;

use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::BuildError;
use crate::FileOptions;
use crate::diff;
use crate::error::invalid_arguments;
use crate::filesystem;
use crate::resolve_path;
use crate::unified_diff;

fn description(options: &FileOptions) -> String {
    format!(
        "Create or replace a UTF-8 file with the complete supplied content, of at most {}. Creates missing parent directories and replaces the file atomically, following existing symlinks. Returns the path, the UTF-8 byte count, and a unified diff from the previous contents, which is null for a new file and when the previous contents could not be read as text, and is cut when it is long. External writers are not coordinated.",
        crate::byte_size(options.max_file_bytes),
    )
}

/// The `write_file` tool. Runs unconfined with the host process's authority.
/// Creates missing parents and atomically replaces regular files, following symlinks. A new file
/// gets the mode the process's umask gives, as a shell's redirection does.
/// Existing targets must allow writing; Unix set-ID files are rejected. Replacing a file keeps
/// its Unix owner, group and mode, but not its ACLs, extended attributes or security labels, so
/// it may change who can access the file. Other hard links retain the old contents.
/// External writers and pathname changes are not coordinated. Cancellation is checked before
/// replacement; blocking I/O cannot be interrupted. Precommit errors preserve the original,
/// but cleanup failure or termination may leave a temporary file. Success follows replacement
/// without further fallible work; power-loss durability is not promised.
pub struct WriteFileTool {
    cwd: PathBuf,
    options: FileOptions,
    description: String,
}

impl WriteFileTool {
    /// Creates a writer with an absolute working directory and `options`. A call writes the path
    /// [`resolve_path`] gives for its `file_path` against the canonical form of `cwd`.
    pub fn new(cwd: impl Into<PathBuf>, options: FileOptions) -> Result<Self, BuildError> {
        options.validate()?;
        let description = description(&options);
        Ok(Self { cwd: filesystem::working_directory(cwd.into())?, options, description })
    }
}

/// What `write_file` takes.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteFileInput {
    /// File path, absolute or relative to the configured working directory. `.` and `..` are
    /// resolved by name, without following symlinks; no ~ or environment-variable expansion.
    pub file_path: PathBuf,
    /// Complete UTF-8 file contents.
    pub content: String,
}

/// What `write_file` returns.
#[derive(Serialize, JsonSchema)]
pub struct WriteFileOutput {
    /// The absolute path written.
    pub path: String,
    /// The UTF-8 byte count written.
    pub bytes_written: usize,
    /// A unified diff from the file's previous contents to the written ones, labelled with the
    /// `file_path` the call gave, cut after 64 KiB with a notice. Null for a new file, and when
    /// the previous contents were not UTF-8 text within the file size limit.
    pub diff: Option<String>,
}

impl Tool for WriteFileTool {
    type Input = WriteFileInput;
    type Output = WriteFileOutput;

    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        &self.description
    }

    async fn call(&self, input: WriteFileInput, cx: Cx) -> Result<WriteFileOutput, ToolError> {
        let WriteFileInput { file_path, content } = input;
        let path = resolve_path(&self.cwd, &file_path)?;
        let label = file_path.display().to_string();
        let max_bytes = self.options.max_file_bytes;
        filesystem::check_size(&path, content.len(), max_bytes)?;
        filesystem::mutate(cx.cancel_token(), move |cancel| {
            let parent =
                path.parent().ok_or_else(|| invalid_arguments("file path must have a parent"))?;
            std::fs::create_dir_all(parent)
                .map_err(|e| filesystem::io_error("create directory", parent, e))?;
            let previous = filesystem::read_text(&path, max_bytes).ok();
            filesystem::check_cancel(&cancel)?;
            filesystem::atomic_write(&path, content.as_bytes(), &cancel)?;
            Ok(WriteFileOutput {
                path: path.display().to_string(),
                bytes_written: content.len(),
                diff: previous
                    .map(|previous| diff::shown(unified_diff(&label, &previous, &content))),
            })
        })
        .await
    }
}
