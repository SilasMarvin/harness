//! `edit`: apply a batch of targeted text replacements to one file.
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
use crate::text_edits::Edit;
use crate::text_edits::apply_edits;

// Descriptions and batch matching are adapted from Pi; see THIRD_PARTY_NOTICES.
const DESCRIPTION: &str = "Apply targeted replacements to one UTF-8 file. Match every oldText against a unique, non-overlapping region of the original file; all edits are validated before one atomic replacement. Combine changes to the same block; keep distant changes separate. Original and resulting files must fit the configured size limit (10 MiB by default).";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: PathBuf,
    edits: Vec<Edit>,
}

/// An unconfined batch editor. All edits are validated before atomic replacement.
/// Matching normalizes line endings and falls back to Unicode/whitespace normalization.
/// File replacement follows the same contract as [`crate::WriteFileTool`].
pub struct EditFileTool {
    cwd: PathBuf,
    options: FileOptions,
}

impl EditFileTool {
    /// Creates an editor with an absolute working directory and a 10 MiB file limit.
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, ToolError> {
        Self::with_options(cwd, FileOptions::default())
    }

    /// Creates an editor with an absolute working directory and explicit file limits.
    pub fn with_options(cwd: impl Into<PathBuf>, options: FileOptions) -> Result<Self, ToolError> {
        options.validate()?;
        Ok(Self { cwd: filesystem::working_directory(cwd.into())?, options })
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path, absolute or relative to the configured working directory. Used literally; no ~ or environment-variable expansion.",
                },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "oldText": {
                                "type": "string",
                                "minLength": 1,
                                "description": "Text to replace, copied exactly from the original file. Must identify one unique region without overlapping another edit.",
                            },
                            "newText": {
                                "type": "string",
                                "description": "Replacement text; use an empty string to delete the matched text.",
                            },
                        },
                        "required": ["oldText", "newText"],
                    },
                },
            },
            "required": ["path", "edits"],
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> harness_core::Result<Content> {
        let Args { path, edits } =
            serde_json::from_value(input).map_err(|e| filesystem::invalid(e.to_string()))?;
        if edits.is_empty() {
            return Err(filesystem::invalid("edits must contain at least one replacement").into());
        }
        let path = filesystem::resolve_path(&self.cwd, &path)?;
        let max_bytes = self.options.max_file_bytes;
        filesystem::mutate(cx.cancel_token(), move |cancel| {
            let contents = filesystem::read_text(&path, max_bytes)?;
            filesystem::check_cancel(&cancel)?;
            let updated = apply_edits(&contents, &edits, max_bytes)?;
            filesystem::check_cancel(&cancel)?;
            filesystem::atomic_write(&path, updated.as_bytes(), &cancel)?;
            Ok(text_content(format!(
                "Successfully replaced {} block(s) in {}.",
                edits.len(),
                path.display(),
            )))
        })
        .await
        .map_err(Into::into)
    }
}
