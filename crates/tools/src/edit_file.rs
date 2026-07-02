//! `edit_file` — replace a substring in a UTF-8 text file on the
//! local filesystem of the host process. Atomic write via sibling
//! temp + `tokio::fs::rename`.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::Block;
use harness_core::Content;
use harness_core::Cx;
use harness_core::Text;
use harness_core::Tool;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use uuid::Uuid;

use crate::error::ToolError;
use crate::error::recoverable;

const DESCRIPTION: &str = r#"Edit an existing UTF-8 text file by absolute path, replacing one substring with another. Provide enough context in `old_string` to make the match unique; set `replace_all: true` if you mean to replace every occurrence. The change is written atomically: on success the file is fully updated, on failure it is untouched.

For wholesale rewrites or to create a new file, write it with `bash` (`cat > path <<'EOF' … EOF`). This tool only edits existing files.

Validation errors: `path_not_absolute`, `file_not_found`, `is_directory`, `file_too_large`, `not_utf8`, `empty_old_string`, `old_string_equals_new_string`, `old_string_not_found`, `multiple_matches`."#;

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct Args {
    file_path: PathBuf,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

pub struct EditFileTool;

impl EditFileTool {
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> Arc<dyn Tool> {
        Arc::new(Self)
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn schema(&self) -> Value {
        json!({
            "description": DESCRIPTION,
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "Absolute path to the file to edit.",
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

    async fn call(&self, input: Value, _cx: Cx) -> Result<Content, harness_core::Error> {
        let Args { file_path, old_string, new_string, replace_all } = serde_json::from_value(input)
            .map_err(|e| ToolError::InvalidArguments { message: e.to_string() })?;
        edit_file(&file_path, &old_string, &new_string, replace_all).await.map_err(Into::into)
    }
}

async fn edit_file(
    path: &Path,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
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
    let metadata = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(recoverable(json!({
                "kind": "file_not_found",
                "path": path.display().to_string(),
            })));
        }
        Err(e) => {
            return Err(ToolError::Execution { message: format!("stat {}: {e}", path.display()) });
        }
    };
    if metadata.is_dir() {
        return Err(recoverable(json!({
            "kind": "is_directory",
            "path": path.display().to_string(),
        })));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(recoverable(json!({
            "kind": "file_too_large",
            "path": path.display().to_string(),
            "size_bytes": metadata.len(),
            "max_bytes": MAX_FILE_BYTES,
        })));
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| ToolError::Execution { message: format!("read {}: {e}", path.display()) })?;
    let contents = std::str::from_utf8(&bytes).map_err(|_| {
        recoverable(json!({
            "kind": "not_utf8",
            "path": path.display().to_string(),
        }))
    })?;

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

    let new_contents = if replace_all {
        contents.replace(old_string, new_string)
    } else {
        contents.replacen(old_string, new_string, 1)
    };

    atomic_write(path, new_contents.as_bytes(), &metadata).await?;

    Ok(vec![Box::new(Text {
        text: serde_json::to_string(&json!({
            "path": path.display().to_string(),
            "replacements": count,
        }))
        .expect("serialize result"),
    }) as Box<dyn Block>])
}

async fn atomic_write(
    target: &Path,
    bytes: &[u8],
    target_metadata: &std::fs::Metadata,
) -> Result<(), ToolError> {
    let parent = target.parent().ok_or_else(|| ToolError::Execution {
        message: format!("target path has no parent: {}", target.display()),
    })?;
    let tmp = parent.join(format!(".edit_file-{}.tmp", Uuid::new_v4()));

    let write_result: Result<(), ToolError> = async {
        tokio::fs::write(&tmp, bytes).await.map_err(|e| ToolError::Execution {
            message: format!("write {}: {e}", tmp.display()),
        })?;
        let file = tokio::fs::OpenOptions::new().write(true).open(&tmp).await.map_err(|e| {
            ToolError::Execution { message: format!("reopen for sync {}: {e}", tmp.display()) }
        })?;
        file.sync_all().await.map_err(|e| ToolError::Execution {
            message: format!("sync_all {}: {e}", tmp.display()),
        })?;
        drop(file);
        #[cfg(unix)]
        tokio::fs::set_permissions(&tmp, target_metadata.permissions()).await.map_err(|e| {
            ToolError::Execution { message: format!("set_permissions {}: {e}", tmp.display()) }
        })?;
        tokio::fs::rename(&tmp, target).await.map_err(|e| ToolError::Execution {
            message: format!("rename {} → {}: {e}", tmp.display(), target.display()),
        })?;
        // fsync the parent directory so the new dirent is durable
        // through a crash, completing the atomic-rename contract.
        sync_parent_dir(parent).await?;
        Ok(())
    }
    .await;

    if write_result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    write_result
}

#[cfg(unix)]
async fn sync_parent_dir(parent: &Path) -> Result<(), ToolError> {
    let dir = tokio::fs::File::open(parent).await.map_err(|e| ToolError::Execution {
        message: format!("open parent {}: {e}", parent.display()),
    })?;
    dir.sync_all().await.map_err(|e| ToolError::Execution {
        message: format!("sync_all parent {}: {e}", parent.display()),
    })
}

#[cfg(not(unix))]
async fn sync_parent_dir(_parent: &Path) -> Result<(), ToolError> {
    Ok(())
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
