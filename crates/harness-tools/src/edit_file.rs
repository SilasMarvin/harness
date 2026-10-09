//! `edit_file`: replace a substring in a UTF-8 text file. Writes atomically through a sibling
//! temp file and a rename.

use std::path::Path;
use std::path::PathBuf;

use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Text;
use harness_core::Tool;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::error::ToolError;
use crate::error::recoverable;

const DESCRIPTION: &str = "Edit an existing UTF-8 text file. Relative file_path values resolve against the configured working directory; absolute paths are allowed. old_string must match exactly and uniquely unless replace_all is true. Replacement preserves all other bytes. The file is replaced atomically after validation; existing symlinks are followed. Use write_file to create or replace an entire file. Changes by these file tools are serialized within the process; external writers are not coordinated.";

#[cfg(test)]
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    file_path: PathBuf,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

/// The `edit_file` tool. Edits any file the host process can write, unconfined, with its
/// authority. Replacement follows symlinks and preserves permissions, but changes the inode
/// and does not preserve ownership, ACLs, or extended attributes. Other hard links retain
/// their old contents. Filesystem work already in progress cannot be interrupted.
pub struct EditFileTool {
    cwd: PathBuf,
    options: crate::FileOptions,
}

impl EditFileTool {
    /// Creates an unconfined editor with a 10 MiB file limit.
    pub fn new(cwd: impl Into<PathBuf>) -> Result<Self, ToolError> {
        Self::with_options(cwd, crate::FileOptions::default())
    }

    /// Creates an editor with an absolute working directory and explicit file limits.
    pub fn with_options(
        cwd: impl Into<PathBuf>,
        options: crate::FileOptions,
    ) -> Result<Self, ToolError> {
        options.validate()?;
        Ok(Self { cwd: crate::filesystem::working_directory(cwd.into())?, options })
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "Path to the file, absolute or relative to the working directory.",
                },
                "old_string": {
                    "type": "string",
                    "description": "Exact substring to replace. Must be non-empty.",
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text.",
                },
                "replace_all": {
                    "type": "boolean",
                    "default": false,
                    "description": "Replace every occurrence instead of requiring a unique match.",
                },
            },
            "required": ["file_path", "old_string", "new_string"],
        })
    }

    async fn call(&self, input: Value, cx: Cx) -> Result<Content, harness_core::Error> {
        let Args { file_path, old_string, new_string, replace_all } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        edit_file_with_options(
            crate::filesystem::resolve_path(&self.cwd, &file_path)?,
            old_string,
            new_string,
            replace_all,
            self.options.clone(),
            cx.cancel_token(),
        )
        .await
        .map_err(Into::into)
    }
}

#[cfg(test)]
async fn edit_file(
    path: &Path,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<Content, ToolError> {
    edit_file_with_options(
        path.into(),
        old_string.into(),
        new_string.into(),
        replace_all,
        crate::FileOptions::default(),
        CancellationToken::new(),
    )
    .await
}

async fn edit_file_with_options(
    path: PathBuf,
    old_string: String,
    new_string: String,
    replace_all: bool,
    options: crate::FileOptions,
    cancel: CancellationToken,
) -> Result<Content, ToolError> {
    crate::filesystem::mutate(cancel, move |cancel| {
        edit_sync(&path, &old_string, &new_string, replace_all, &options, &cancel)
    })
    .await
}

fn edit_sync(
    path: &Path,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    options: &crate::FileOptions,
    cancel: &CancellationToken,
) -> Result<Content, ToolError> {
    if old_string.is_empty() {
        return Err(recoverable(json!({ "kind": "empty_old_string" })));
    }
    if old_string == new_string {
        return Err(recoverable(json!({
            "kind": "old_string_equals_new_string",
        })));
    }
    if !path.is_absolute() {
        return Err(recoverable(json!({
            "kind": "path_not_absolute",
            "path": path.display().to_string(),
        })));
    }
    let contents = crate::filesystem::read_text(path, options.max_file_bytes)?;
    crate::filesystem::check_cancel(cancel)?;

    let count = contents.matches(old_string).count();
    if count == 0 {
        return Err(recoverable(json!({
            "kind": "old_string_not_found",
            "path": path.display().to_string(),
        })));
    }
    if count > 1 && !replace_all {
        return Err(recoverable(json!({
            "kind": "multiple_matches",
            "path": path.display().to_string(),
            "count": count,
        })));
    }

    let replacements = if replace_all { count } else { 1 };
    let size = contents
        .len()
        .checked_sub(old_string.len() * replacements)
        .and_then(|size| {
            new_string.len().checked_mul(replacements).and_then(|added| size.checked_add(added))
        })
        .ok_or_else(|| crate::filesystem::invalid("replacement size overflow"))?;
    crate::filesystem::check_size(path, size, options.max_file_bytes)?;
    let new_contents = if replace_all {
        contents.replace(old_string, new_string)
    } else {
        contents.replacen(old_string, new_string, 1)
    };

    crate::filesystem::atomic_write(path, new_contents.as_bytes(), cancel)?;

    Ok(vec![Box::new(Text {
        text: serde_json::to_string(&json!({
            "path": path.display().to_string(),
            "replacements": count,
        }))
        .expect("serialize result"),
    }) as Box<dyn Block>])
}

#[cfg(test)]
mod tests {
    use harness_core::Content;
    use tempfile::TempDir;

    use super::*;

    async fn call(args: Value) -> Result<Content, ToolError> {
        let Args { file_path, old_string, new_string, replace_all } = serde_json::from_value(args)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        edit_file(&file_path, &old_string, &new_string, replace_all).await
    }

    fn structured(out: Content) -> Value {
        let mut s = String::new();
        for b in out {
            if let Some(t) = b.as_any().downcast_ref::<Text>() {
                s.push_str(&t.text);
            }
        }
        serde_json::from_str(&s).expect("parse structured json")
    }

    async fn snapshot(path: &Path) -> Vec<u8> {
        tokio::fs::read(path).await.expect("read snapshot")
    }

    #[tokio::test]
    async fn replaces_unique_occurrence() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("a.txt");
        tokio::fs::write(&path, "alpha BETA gamma\n").await.expect("write");

        let out = call(json!({
            "file_path": &path,
            "old_string": "BETA",
            "new_string": "beta",
        }))
        .await
        .expect("edit");
        let v = structured(out);
        assert_eq!(v["replacements"], 1);

        let after = tokio::fs::read(&path).await.expect("read");
        assert_eq!(after, b"alpha beta gamma\n");
    }

    #[tokio::test]
    async fn multiple_matches_rejected_without_replace_all() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("a.txt");
        tokio::fs::write(&path, "x x x\n").await.expect("write");
        let before = snapshot(&path).await;

        let err = call(json!({
            "file_path": &path,
            "old_string": "x",
            "new_string": "y",
        }))
        .await
        .expect_err("multiple matches without replace_all rejected");

        match err {
            ToolError::Recoverable { value } => {
                assert_eq!(value["kind"], "multiple_matches");
                assert_eq!(value["count"], 3);
            }
            other => panic!("expected Recoverable, got {other:?}"),
        }
        assert_eq!(snapshot(&path).await, before, "file must be byte-identical");
    }

    #[tokio::test]
    async fn replace_all_hits_every_occurrence() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("a.txt");
        tokio::fs::write(&path, "x x x\n").await.expect("write");

        let out = call(json!({
            "file_path": &path,
            "old_string": "x",
            "new_string": "y",
            "replace_all": true,
        }))
        .await
        .expect("edit");
        let v = structured(out);
        assert_eq!(v["replacements"], 3);
        assert_eq!(tokio::fs::read(&path).await.expect("read"), b"y y y\n");
    }

    #[tokio::test]
    async fn old_string_not_found_leaves_file() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("a.txt");
        tokio::fs::write(&path, "hello world\n").await.expect("write");
        let before = snapshot(&path).await;

        let err = call(json!({
            "file_path": &path,
            "old_string": "absent",
            "new_string": "x",
        }))
        .await
        .expect_err("missing old_string rejected");
        match err {
            ToolError::Recoverable { value } => {
                assert_eq!(value["kind"], "old_string_not_found");
            }
            other => panic!("expected Recoverable, got {other:?}"),
        }
        assert_eq!(snapshot(&path).await, before);
    }

    #[tokio::test]
    async fn empty_old_string_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("a.txt");
        tokio::fs::write(&path, "hello\n").await.expect("write");
        let before = snapshot(&path).await;

        let err = call(json!({
            "file_path": &path,
            "old_string": "",
            "new_string": "x",
        }))
        .await
        .expect_err("empty old_string rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "empty_old_string"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
        assert_eq!(snapshot(&path).await, before);
    }

    #[tokio::test]
    async fn no_change_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("a.txt");
        tokio::fs::write(&path, "hello\n").await.expect("write");

        let err = call(json!({
            "file_path": &path,
            "old_string": "same",
            "new_string": "same",
        }))
        .await
        .expect_err("no-change rejected");
        match err {
            ToolError::Recoverable { value } => {
                assert_eq!(value["kind"], "old_string_equals_new_string");
            }
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn relative_path_rejected() {
        let err = call(json!({
            "file_path": "relative/path.txt",
            "old_string": "a",
            "new_string": "b",
        }))
        .await
        .expect_err("relative path rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "path_not_absolute"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_file_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("ghost.txt");

        let err = call(json!({
            "file_path": path,
            "old_string": "a",
            "new_string": "b",
        }))
        .await
        .expect_err("missing file rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "file_not_found"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn directory_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let err = call(json!({
            "file_path": dir.path(),
            "old_string": "a",
            "new_string": "b",
        }))
        .await
        .expect_err("directory rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "is_directory"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_utf8_rejected_and_file_untouched() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("bin.dat");
        tokio::fs::write(&path, [0x80u8, 0x81, 0x82]).await.expect("write");
        let before = snapshot(&path).await;

        let err = call(json!({
            "file_path": &path,
            "old_string": "x",
            "new_string": "y",
        }))
        .await
        .expect_err("non-utf8 rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "not_utf8"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
        assert_eq!(snapshot(&path).await, before);
    }

    #[tokio::test]
    async fn file_too_large_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("big.txt");
        let buf = vec![b'a'; (MAX_FILE_BYTES + 1) as usize];
        tokio::fs::write(&path, buf).await.expect("write");

        let err = call(json!({
            "file_path": &path,
            "old_string": "a",
            "new_string": "b",
        }))
        .await
        .expect_err("large file rejected");
        match err {
            ToolError::Recoverable { value } => assert_eq!(value["kind"], "file_too_large"),
            other => panic!("expected Recoverable, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preserves_unix_mode() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("mode.sh");
        tokio::fs::write(&path, "echo hi\n").await.expect("write");
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .await
            .expect("set mode");

        call(json!({
            "file_path": &path,
            "old_string": "hi",
            "new_string": "ho",
        }))
        .await
        .expect("edit");

        let mode = tokio::fs::metadata(&path).await.expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
}
