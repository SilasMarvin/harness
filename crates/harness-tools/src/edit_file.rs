//! `edit`: apply a batch of targeted text replacements to one file.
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
use crate::text_edits::Edit;
use crate::text_edits::apply_edits;
use crate::unified_diff;

// Descriptions and batch matching are adapted from Pi; see THIRD_PARTY_NOTICES.
fn description(options: &FileOptions) -> String {
    format!(
        "Apply targeted replacements to one UTF-8 file. Match every old_text against a unique, non-overlapping region of the original file; all edits are validated before one atomic replacement. Combine changes to the same block; keep distant changes separate. Original and resulting files must be at most {}. Returns the path and a unified diff of the change, cut when it is long.",
        crate::byte_size(options.max_file_bytes),
    )
}

/// What `edit` takes.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditInput {
    /// File path, absolute or relative to the configured working directory. `.` and `..` are
    /// resolved by name, without following symlinks; no ~ or environment-variable expansion.
    pub file_path: PathBuf,
    /// One or more targeted replacements. Each edit is matched against the original file, not
    /// incrementally. Do not include overlapping or nested edits. If two changes touch the same
    /// block or nearby lines, merge them into one edit instead.
    #[schemars(length(min = 1))]
    pub edits: Vec<Edit>,
}

/// What `edit` returns.
#[derive(Serialize, JsonSchema)]
pub struct EditOutput {
    /// The absolute path edited.
    pub path: String,
    /// A unified diff from the original file to the edited one, labelled with the `file_path` the
    /// call gave, cut after 64 KiB with a notice.
    pub diff: String,
}

/// An unconfined batch editor. All edits are validated before atomic replacement.
/// [`apply_edits`] says what each edit matches and changes.
/// File replacement follows the same contract as [`crate::WriteFileTool`]: replacing a file keeps
/// its Unix owner, group and mode, but not its ACLs, extended attributes or security labels.
pub struct EditTool {
    cwd: PathBuf,
    options: FileOptions,
    description: String,
}

impl EditTool {
    /// Creates an editor with an absolute working directory and `options`. A call acts on the
    /// path [`resolve_path`] gives for its `file_path` against the canonical form of `cwd`.
    pub fn new(cwd: impl Into<PathBuf>, options: FileOptions) -> Result<Self, BuildError> {
        options.validate()?;
        let description = description(&options);
        Ok(Self { cwd: filesystem::working_directory(cwd.into())?, options, description })
    }
}

impl Tool for EditTool {
    type Input = EditInput;
    type Output = EditOutput;

    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        &self.description
    }

    async fn call(&self, input: EditInput, cx: Cx) -> Result<EditOutput, ToolError> {
        let EditInput { file_path, edits } = input;
        if edits.is_empty() {
            return Err(invalid_arguments("edits must contain at least one replacement"));
        }
        let path = resolve_path(&self.cwd, &file_path)?;
        let label = file_path.display().to_string();
        let max_bytes = self.options.max_file_bytes;
        filesystem::mutate(cx.cancel_token(), move |cancel| {
            let contents = filesystem::read_text(&path, max_bytes)?;
            filesystem::check_cancel(&cancel)?;
            let updated = apply_edits(&contents, &edits, max_bytes)?;
            filesystem::check_cancel(&cancel)?;
            filesystem::atomic_write(&path, updated.as_bytes(), &cancel)?;
            let path = path.display().to_string();
            let diff = diff::shown(unified_diff(&label, &contents, &updated));
            Ok(EditOutput { path, diff })
        })
        .await
    }
}
