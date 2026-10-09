//! Shared bounded file I/O. Mutations retain their lock through blocking filesystem work.
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ToolError;
use crate::error::recoverable;

/// Limits shared by file tools. Paths are literal filesystem paths; no shell expansion occurs.
#[derive(Clone, Debug)]
pub struct FileOptions {
    /// Maximum input or resulting file size in bytes. Defaults to 10 MiB.
    pub max_file_bytes: u64,
}

impl Default for FileOptions {
    fn default() -> Self {
        Self { max_file_bytes: 10 * 1024 * 1024 }
    }
}

impl FileOptions {
    pub(crate) fn validate(&self) -> Result<(), ToolError> {
        if self.max_file_bytes == 0 || self.max_file_bytes >= usize::MAX as u64 {
            return Err(invalid("max_file_bytes must be positive and fit in memory"));
        }
        Ok(())
    }
}

pub(crate) fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidArguments { message: message.into() }
}

pub(crate) fn io_error(operation: &str, path: &Path, error: std::io::Error) -> ToolError {
    ToolError::Execution { message: format!("{operation} {}: {error}", path.display()) }
}

pub(crate) fn working_directory(path: PathBuf) -> Result<PathBuf, ToolError> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(invalid("working directory must be an existing absolute directory"));
    }
    std::fs::canonicalize(&path).map_err(|e| io_error("resolve", &path, e))
}

/// Windows drive-relative and root-relative paths depend on ambient state rather than the
/// configured cwd.
pub(crate) fn resolve_path(cwd: &Path, path: &Path) -> Result<PathBuf, ToolError> {
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    if path.has_root()
        || path.components().any(|component| matches!(component, std::path::Component::Prefix(_)))
    {
        return Err(invalid(
            "file path must be fully absolute or relative to the working directory",
        ));
    }
    Ok(cwd.join(path))
}

pub(crate) fn check_cancel(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        Err(ToolError::Cancelled { reason: "cancelled".into() })
    } else {
        Ok(())
    }
}

pub(crate) fn read_text(path: &Path, max_bytes: u64) -> Result<String, ToolError> {
    // Windows cannot open a directory with the ordinary read-only file flags.
    #[cfg(windows)]
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(recoverable(serde_json::json!({
            "kind":"is_directory", "path":path.display().to_string(),
        })));
    }
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Opening a FIFO must not block before we can reject its file type.
        open.custom_flags(libc::O_NONBLOCK);
    }
    let file = open.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            recoverable(
                serde_json::json!({"kind":"file_not_found", "path":path.display().to_string()}),
            )
        } else {
            io_error("open", path, e)
        }
    })?;
    let metadata = file.metadata().map_err(|e| io_error("stat", path, e))?;
    if !metadata.is_file() {
        return Err(recoverable(serde_json::json!({
            "kind": if metadata.is_dir() { "is_directory" } else { "not_regular_file" },
            "path": path.display().to_string(),
        })));
    }
    if metadata.len() > max_bytes {
        return Err(recoverable(
            serde_json::json!({"kind":"file_too_large", "path":path.display().to_string(), "size_bytes":metadata.len(), "max_bytes":max_bytes}),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).map_err(|e| io_error("read", path, e))?;
    check_size(path, bytes.len(), max_bytes)?;
    String::from_utf8(bytes).map_err(|_| {
        recoverable(serde_json::json!({"kind":"not_utf8", "path":path.display().to_string()}))
    })
}

pub(crate) fn check_size(path: &Path, size: usize, max_bytes: u64) -> Result<(), ToolError> {
    if size as u64 > max_bytes {
        Err(recoverable(serde_json::json!({
            "kind":"file_too_large", "path":path.display().to_string(), "size_bytes":size, "max_bytes":max_bytes,
        })))
    } else {
        Ok(())
    }
}

// One process-wide queue also serializes symlink aliases and separate tool instances.
static MUTATIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn mutate<T: Send + 'static>(
    cancel: CancellationToken,
    work: impl FnOnce(CancellationToken) -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    let guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ToolError::Cancelled { reason: "cancelled".into() }),
        guard = MUTATIONS.lock() => guard,
    };
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        check_cancel(&cancel)?;
        work(cancel)
    })
    .await
    .map_err(|e| ToolError::Execution { message: format!("file worker: {e}") })?
}

/// Replaces a regular file atomically, following an existing symlink to its target.
/// Cancellation is checked before the rename; after that commit point success is returned.
pub(crate) fn atomic_write(
    path: &Path,
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    let target = match std::fs::symlink_metadata(path) {
        Ok(_) => std::fs::canonicalize(path).map_err(|e| io_error("resolve", path, e))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_owned(),
        Err(e) => return Err(io_error("stat", path, e)),
    };
    let metadata = match std::fs::metadata(&target) {
        Ok(metadata) if metadata.is_file() => Some(metadata),
        Ok(_) => {
            return Err(recoverable(
                serde_json::json!({"kind":"not_regular_file", "path":path.display().to_string()}),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error("stat", &target, e)),
    };
    let parent = target.parent().ok_or_else(|| invalid("file path must have a parent"))?;
    let temporary = parent.join(format!(".harness-{}.tmp", Uuid::new_v4()));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut file = open.open(&temporary).map_err(|e| io_error("create", &temporary, e))?;
    let cleanup = TemporaryFile(temporary);
    file.write_all(bytes).map_err(|e| io_error("write", &cleanup.0, e))?;
    if let Some(metadata) = metadata {
        file.set_permissions(metadata.permissions())
            .map_err(|e| io_error("permissions", &cleanup.0, e))?;
    }
    file.sync_all().map_err(|e| io_error("sync", &cleanup.0, e))?;
    drop(file);
    check_cancel(cancel)?;
    std::fs::rename(&cleanup.0, &target).map_err(|e| io_error("rename", &target, e))?;
    Ok(())
}

struct TemporaryFile(PathBuf);
impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let removed = std::fs::remove_file(&self.0);
        #[cfg(windows)]
        if removed.is_err() {
            // Some Windows filesystems cannot delete a readonly file directly.
            if let Ok(metadata) = std::fs::metadata(&self.0) {
                let mut permissions = metadata.permissions();
                permissions.set_readonly(false);
                let _ = std::fs::set_permissions(&self.0, permissions);
                let _ = std::fs::remove_file(&self.0);
            }
        }
        #[cfg(not(windows))]
        let _ = removed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_and_absolute_paths() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(resolve_path(&cwd, Path::new("nested/file")).unwrap(), cwd.join("nested/file"));
        let absolute = cwd.join("elsewhere");
        assert_eq!(resolve_path(&cwd, &absolute).unwrap(), absolute);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_ambient_windows_paths() {
        let cwd = Path::new(r"C:\workspace");
        for path in [r"C:relative", r"D:", r"\rooted"] {
            assert!(resolve_path(cwd, Path::new(path)).is_err(), "{path}");
        }
        for path in [r"D:\absolute", r"\\server\share\file"] {
            assert_eq!(resolve_path(cwd, Path::new(path)).unwrap(), Path::new(path));
        }
    }

    #[cfg(windows)]
    #[test]
    fn cleans_up_readonly_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temporary");
        std::fs::write(&path, b"private").unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        drop(TemporaryFile(path.clone()));
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_error_paths_are_displayed_without_panicking() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(vec![0xff]));
        assert!(check_size(&path, 2, 1).unwrap_err().to_string().contains("file_too_large"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_worker_retains_lock_and_waiters_can_cancel() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first = tokio::spawn(mutate(CancellationToken::new(), move |_| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            Ok(())
        }));
        entered_rx.await.unwrap();
        first.abort();
        let _ = first.await;
        let cancelled = CancellationToken::new();
        let waiter_cancel = cancelled.clone();
        let waiter = tokio::spawn(mutate::<()>(waiter_cancel, |_| panic!("cancelled waiter ran")));
        cancelled.cancel();
        assert!(matches!(waiter.await.unwrap(), Err(ToolError::Cancelled { .. })));
        let mut next = tokio::spawn(mutate(CancellationToken::new(), |_| Ok(())));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut next).await.is_err()
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), next)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
