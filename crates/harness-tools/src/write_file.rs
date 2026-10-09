//! Create or replace UTF-8 files with an atomic rename.
use std::path::PathBuf;

use async_trait::async_trait;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Tool;
use harness_core::text_content;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::FileOptions;
use crate::ToolError;
use crate::filesystem;

/// The `write_file` tool. Runs unconfined with the host process's authority.
/// Creates missing parents and atomically replaces regular files, following symlinks.
/// Existing targets must allow writing; Unix set-ID files are rejected. Unix owner/group/mode
/// and Linux/macOS ACLs are preserved; other hard links retain the old contents.
/// Other-platform ACLs, xattrs and security labels are not preserved. External writers,
/// pathname changes and account-name changes are not coordinated.
/// Cancellation is checked before replacement; blocking I/O cannot be interrupted.
/// Precommit errors preserve the original; cleanup failure or termination may leave a temp.
/// Success follows replacement without further fallible work; power-loss durability is not
/// promised. Linux needs the libacl development package and runtime `libacl.so.1`; macOS uses
/// system APIs. exacl's host-based linking requires a workaround for Linux/macOS cross-compilation.
pub struct WriteFileTool {
    cwd: PathBuf,
    options: FileOptions,
}

impl WriteFileTool {
    /// Creates a writer with an absolute working directory and a 10 MiB file limit.
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, ToolError> {
        Self::with_options(cwd, FileOptions::default())
    }

    /// Creates a writer with explicit file limits.
    pub fn with_options(cwd: impl Into<PathBuf>, options: FileOptions) -> Result<Self, ToolError> {
        options.validate()?;
        Ok(Self { cwd: filesystem::working_directory(cwd.into())?, options })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    file_path: PathBuf,
    content: String,
}

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Create or replace a UTF-8 file with the complete supplied content, within the configured size limit (10 MiB by default). Creates missing parent directories and replaces the file atomically, following existing symlinks. Returns the path and UTF-8 byte count. External writers are not coordinated."
    }

    fn schema(&self) -> Value {
        json!({
            "type":"object", "additionalProperties":false,
            "properties":{
                "file_path":{"type":"string", "description":"File path, absolute or relative to the configured working directory. Used literally; no ~ or environment-variable expansion."},
                "content":{"type":"string", "description":"Complete UTF-8 file contents."}
            },
            "required":["file_path", "content"]
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        let Args { file_path, content } =
            serde_json::from_value(input).map_err(|e| filesystem::invalid(e.to_string()))?;
        let path = filesystem::resolve_path(&self.cwd, &file_path)?;
        filesystem::check_size(&path, content.len(), self.options.max_file_bytes)?;
        filesystem::mutate(cx.cancel_token(), move |cancel| {
            let parent =
                path.parent().ok_or_else(|| filesystem::invalid("file path must have a parent"))?;
            std::fs::create_dir_all(parent)
                .map_err(|e| filesystem::io_error("create directory", parent, e))?;
            filesystem::atomic_write(&path, content.as_bytes(), &cancel)?;
            Ok(text_content(
                json!({"path":path.display().to_string(), "bytes_written":content.len()})
                    .to_string(),
            ))
        })
        .await
        .map_err(Into::into)
    }
}
