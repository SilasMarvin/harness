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
///
/// Missing parent directories are created. Existing symlinks are followed and file permissions
/// are preserved. Atomic replacement changes the inode, so other hard links keep their old data.
/// Ownership, extended attributes, and ACLs are not preserved by replacement.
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
        "Create or replace a UTF-8 file. Relative file_path values resolve against the configured working directory; absolute paths are allowed. Creates missing parent directories. Writes through a sibling temporary file and atomic rename, following existing symlinks. Returns the path and UTF-8 byte count. Changes by these file tools are serialized within the process; external writers are not coordinated."
    }

    fn schema(&self) -> Value {
        json!({
            "type":"object", "additionalProperties":false,
            "properties":{
                "file_path":{"type":"string", "description":"Absolute or working-directory-relative file path."},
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
