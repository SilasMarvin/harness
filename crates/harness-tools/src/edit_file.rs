//! `edit`: apply a batch of targeted text replacements to one file.
use std::path::PathBuf;

use async_trait::async_trait;
use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::Error;
use crate::FileOptions;
use crate::filesystem;
use crate::text_edits::Edit;
use crate::text_edits::apply_edits;

// Descriptions and batch matching are adapted from Pi; see THIRD_PARTY_NOTICES.
const DESCRIPTION: &str = "Apply targeted replacements to one UTF-8 file. Match every oldText against a unique, non-overlapping region of the original file; all edits are validated before one atomic replacement. Combine changes to the same block; keep distant changes separate. Original and resulting files must fit the configured size limit (10 MiB by default).";

/// What `edit` takes.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFileInput {
    /// File path, absolute or relative to the configured working directory. Used literally; no ~
    /// or environment-variable expansion.
    pub path: PathBuf,
    /// One or more targeted replacements. Each edit is matched against the original file, not
    /// incrementally. Do not include overlapping or nested edits. If two changes touch the same
    /// block or nearby lines, merge them into one edit instead.
    #[schemars(length(min = 1))]
    pub edits: Vec<Edit>,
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
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, Error> {
        Self::with_options(cwd, FileOptions::default())
    }

    /// Creates an editor with an absolute working directory and explicit file limits.
    pub fn with_options(cwd: impl Into<PathBuf>, options: FileOptions) -> Result<Self, Error> {
        options.validate()?;
        Ok(Self { cwd: filesystem::working_directory(cwd.into())?, options })
    }
}

#[async_trait]
impl Tool for EditFileTool {
    type Input = EditFileInput;
    type Output = String;

    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    async fn call(&self, input: EditFileInput, cx: Cx) -> Result<String, ToolError> {
        let EditFileInput { path, edits } = input;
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
            Ok(format!("Successfully replaced {} block(s) in {}.", edits.len(), path.display()))
        })
        .await
        .map_err(Into::into)
    }
}
