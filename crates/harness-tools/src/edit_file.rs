//! `edit`: apply a batch of targeted text replacements to one file.
use std::path::Path;
use std::path::PathBuf;

use harness_core::Cx;
use harness_core::Tool;
use harness_core::ToolError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::BuildError;
use crate::FileOptions;
use crate::error::invalid_arguments;
use crate::filesystem;
use crate::text_edits::Edit;
use crate::text_edits::apply_edits;

// Descriptions and batch matching are adapted from Pi; see THIRD_PARTY_NOTICES.
const DESCRIPTION: &str = "Apply targeted replacements to one UTF-8 file. Match every old_text against a unique, non-overlapping region of the original file; all edits are validated before one atomic replacement. Combine changes to the same block; keep distant changes separate. Original and resulting files must fit the configured size limit (10 MiB by default). Returns the path and a unified diff of the change.";

/// What `edit` takes.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFileInput {
    /// File path, absolute or relative to the configured working directory. Used literally; no ~
    /// or environment-variable expansion.
    pub file_path: PathBuf,
    /// One or more targeted replacements. Each edit is matched against the original file, not
    /// incrementally. Do not include overlapping or nested edits. If two changes touch the same
    /// block or nearby lines, merge them into one edit instead.
    #[schemars(length(min = 1))]
    pub edits: Vec<Edit>,
}

/// What `edit` returns.
#[derive(Serialize, JsonSchema)]
pub struct EditFileOutput {
    /// The absolute path edited.
    pub path: String,
    /// A unified diff from the original file to the edited one.
    pub diff: String,
}

/// An unconfined batch editor. All edits are validated before atomic replacement.
/// Matching normalizes line endings and falls back to Unicode/whitespace normalization.
/// File replacement follows the same contract as [`crate::WriteFileTool`]: replacing a file keeps
/// its Unix owner, group and mode, but not its ACLs, extended attributes or security labels.
pub struct EditFileTool {
    cwd: PathBuf,
    options: FileOptions,
}

impl EditFileTool {
    /// Creates an editor with an absolute working directory and a 10 MiB file limit.
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, BuildError> {
        Self::with_options(cwd, FileOptions::default())
    }

    /// Creates an editor with an absolute working directory and explicit file limits.
    pub fn with_options(cwd: impl Into<PathBuf>, options: FileOptions) -> Result<Self, BuildError> {
        options.validate()?;
        Ok(Self { cwd: filesystem::working_directory(cwd.into())?, options })
    }

    /// The path a call with `file_path` acts on: an absolute path as given, a relative one joined
    /// to the canonical working directory. Fails as the call would for any other path.
    pub fn resolve_path(&self, file_path: &Path) -> Result<PathBuf, ToolError> {
        filesystem::resolve_path(&self.cwd, file_path)
    }
}

impl Tool for EditFileTool {
    type Input = EditFileInput;
    type Output = EditFileOutput;

    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    async fn call(&self, input: EditFileInput, cx: Cx) -> Result<EditFileOutput, ToolError> {
        let EditFileInput { file_path, edits } = input;
        if edits.is_empty() {
            return Err(invalid_arguments("edits must contain at least one replacement"));
        }
        let path = self.resolve_path(&file_path)?;
        let max_bytes = self.options.max_file_bytes;
        filesystem::mutate(cx.cancel_token(), move |cancel| {
            let contents = filesystem::read_text(&path, max_bytes)?;
            filesystem::check_cancel(&cancel)?;
            let updated = apply_edits(&contents, &edits, max_bytes)?;
            filesystem::check_cancel(&cancel)?;
            filesystem::atomic_write(&path, updated.as_bytes(), &cancel)?;
            let path = path.display().to_string();
            let diff = similar::TextDiff::from_lines(&contents, &updated)
                .unified_diff()
                .header(&path, &path)
                .to_string();
            Ok(EditFileOutput { path, diff })
        })
        .await
    }
}
