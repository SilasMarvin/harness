//! Shared bounded file I/O. Mutations retain their lock through blocking filesystem work.
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use harness_core::CancelCause;
use harness_core::ToolError;
use tokio_util::sync::CancellationToken;

use crate::BuildError;
use crate::error::execution_failed;
use crate::error::failed;
use crate::error::invalid_arguments;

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
    pub(crate) fn validate(&self) -> Result<(), BuildError> {
        if self.max_file_bytes == 0 || self.max_file_bytes >= usize::MAX as u64 {
            return Err(BuildError::InvalidOptions(
                "max_file_bytes must be positive and fit in memory".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn io_error(operation: &str, path: &Path, error: std::io::Error) -> ToolError {
    execution_failed(format!("{operation} {}: {error}", path.display()))
}

pub(crate) fn working_directory(path: PathBuf) -> Result<PathBuf, BuildError> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(BuildError::NotADirectory(path));
    }
    std::fs::canonicalize(&path).map_err(|source| BuildError::ResolveDirectory { path, source })
}

/// The absolute path a file tool acts on for `file_path`: `file_path` itself when absolute, else
/// `file_path` joined to `cwd`, with `.` and `..` components removed lexically. The filesystem is
/// not read, so `link/..` resolves to the directory holding `link` whatever `link` points to, and
/// `..` at the root stays at the root.
///
/// Fails when `cwd` is not absolute, and for a Windows path that is neither absolute nor relative
/// to `cwd`, such as `C:file` or `\file`.
pub fn resolve_path(cwd: &Path, file_path: &Path) -> Result<PathBuf, ToolError> {
    use std::path::Component;

    if !cwd.is_absolute() {
        return Err(invalid_arguments(format!(
            "working directory {} must be absolute",
            cwd.display()
        )));
    }
    let joined = if file_path.is_absolute() {
        file_path.to_owned()
    } else if file_path.has_root()
        || file_path.components().any(|component| matches!(component, Component::Prefix(_)))
    {
        // Windows drive-relative and root-relative paths depend on ambient state, not on `cwd`.
        return Err(invalid_arguments(
            "file path must be fully absolute or relative to the working directory",
        ));
    } else {
        cwd.join(file_path)
    };
    let mut resolved = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            component => resolved.push(component),
        }
    }
    Ok(resolved)
}

pub(crate) fn check_cancel(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() { Err(ToolError::Cancelled(CancelCause::Cancelled)) } else { Ok(()) }
}

pub(crate) fn read_text(path: &Path, max_bytes: u64) -> Result<String, ToolError> {
    // Windows cannot open a directory with the ordinary read-only file flags.
    #[cfg(windows)]
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(failed(serde_json::json!({
            "kind":"is_directory", "path":path.display().to_string(),
        })));
    }
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Opening a FIFO must not block, nor a terminal become this process's controlling one,
        // before we can reject its file type.
        open.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = open.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            failed(serde_json::json!({"kind":"file_not_found", "path":path.display().to_string()}))
        } else {
            io_error("open", path, e)
        }
    })?;
    let metadata = file.metadata().map_err(|e| io_error("stat", path, e))?;
    if !metadata.is_file() {
        return Err(failed(serde_json::json!({
            "kind": if metadata.is_dir() { "is_directory" } else { "not_regular_file" },
            "path": path.display().to_string(),
        })));
    }
    if metadata.len() > max_bytes {
        return Err(failed(
            serde_json::json!({"kind":"file_too_large", "path":path.display().to_string(), "size_bytes":metadata.len(), "max_bytes":max_bytes}),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).map_err(|e| io_error("read", path, e))?;
    check_size(path, bytes.len(), max_bytes)?;
    String::from_utf8(bytes).map_err(|_| {
        failed(serde_json::json!({"kind":"not_utf8", "path":path.display().to_string()}))
    })
}

pub(crate) fn check_size(path: &Path, size: usize, max_bytes: u64) -> Result<(), ToolError> {
    if size as u64 > max_bytes {
        Err(failed(serde_json::json!({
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
        _ = cancel.cancelled() => return Err(ToolError::Cancelled(CancelCause::Cancelled)),
        guard = MUTATIONS.lock() => guard,
    };
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        check_cancel(&cancel)?;
        work(cancel)
    })
    .await
    .map_err(|e| execution_failed(format!("file worker: {e}")))?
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
        Ok(metadata) if metadata.is_file() => {
            let mut open = std::fs::OpenOptions::new();
            open.write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open.custom_flags(libc::O_NONBLOCK);
            }
            // Directory replacement authority alone must not bypass write authorization.
            let file = open.open(&target).map_err(|e| io_error("open for writing", &target, e))?;
            let metadata = file.metadata().map_err(|e| io_error("stat", &target, e))?;
            if !metadata.is_file() {
                return Err(failed(serde_json::json!({
                    "kind": "not_regular_file", "path": path.display().to_string(),
                })));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.mode() & 0o6000 != 0 {
                    return Err(failed(serde_json::json!({
                        "kind": "unsupported_file_mode", "path": path.display().to_string(),
                        "message": "editing setuid or setgid files is not supported",
                    })));
                }
            }
            Some(metadata)
        }
        Ok(_) => {
            return Err(failed(serde_json::json!({
                "kind": "not_regular_file", "path": path.display().to_string(),
            })));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error("stat", &target, e)),
    };
    let parent =
        target.parent().ok_or_else(|| invalid_arguments("file path must have a parent"))?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".harness-");
    #[cfg(unix)]
    if metadata.is_none() {
        use std::os::unix::fs::PermissionsExt;
        // The umask applies. A replacement stays private until it has the original's mode.
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut temporary =
        builder.tempfile_in(parent).map_err(|e| io_error("create temporary", parent, e))?;
    let result = (|| {
        temporary.write_all(bytes).map_err(|e| io_error("write", temporary.path(), e))?;
        if let Some(metadata) = metadata.as_ref() {
            preserve_metadata(temporary.as_file(), metadata, temporary.path())?;
        }
        temporary.as_file().sync_all().map_err(|e| io_error("sync", temporary.path(), e))?;
        check_cancel(cancel)
    })();
    if let Err(error) = result {
        // Cleanup failures are reported while the destination is still unchanged.
        return match temporary.close() {
            Ok(()) => Err(error),
            Err(cleanup) => {
                Err(execution_failed(format!("{error}; temporary cleanup failed: {cleanup}")))
            }
        };
    }
    temporary.persist(&target).map_err(|error| {
        let failure = io_error("replace", &target, error.error);
        match error.file.close() {
            Ok(()) => failure,
            Err(cleanup) => {
                execution_failed(format!("{failure}; temporary cleanup failed: {cleanup}"))
            }
        }
    })?;
    // No fallible operation follows publication; directory durability is not promised.
    Ok(())
}

fn preserve_metadata(
    file: &std::fs::File,
    original: &std::fs::Metadata,
    path: &Path,
) -> Result<(), ToolError> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let current = file.metadata().map_err(|e| io_error("stat", path, e))?;
        if current.uid() != original.uid() || current.gid() != original.gid() {
            // SAFETY: file owns a live descriptor and the IDs came from filesystem metadata.
            let result = unsafe { libc::fchown(file.as_raw_fd(), original.uid(), original.gid()) };
            if result != 0 {
                return Err(io_error("preserve ownership", path, std::io::Error::last_os_error()));
            }
        }
    }
    file.set_permissions(original.permissions()).map_err(|e| io_error("permissions", path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let actual = file.metadata().map_err(|e| io_error("stat", path, e))?;
        if actual.uid() != original.uid()
            || actual.gid() != original.gid()
            || actual.mode() & 0o7777 != original.mode() & 0o7777
        {
            return Err(failed(serde_json::json!({
                "kind": "metadata_not_preserved",
                "path": path.display().to_string(),
            })));
        }
    }
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn normalises_dot_and_dot_dot_lexically() {
        let cwd = Path::new("/work/repo");
        for (path, resolved) in [
            ("./a/./b", "/work/repo/a/b"),
            ("a/../b", "/work/repo/b"),
            ("../other/file", "/work/other/file"),
            ("../../../../etc/passwd", "/etc/passwd"),
            ("a/..", "/work/repo"),
            ("/abs/./x/../y", "/abs/y"),
            ("/..", "/"),
        ] {
            assert_eq!(resolve_path(cwd, Path::new(path)).unwrap(), Path::new(resolved), "{path}");
        }
    }

    #[test]
    fn a_relative_working_directory_is_an_error() {
        let error = resolve_path(Path::new("work"), Path::new("file")).unwrap_err();
        assert!(error.to_string().contains("must be absolute"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::os::unix::fs::symlink("/", cwd.join("link")).unwrap();
        assert_eq!(resolve_path(&cwd, Path::new("link/../file")).unwrap(), cwd.join("file"));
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

    #[cfg(unix)]
    #[test]
    fn non_utf8_error_paths_are_displayed_without_panicking() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(vec![0xff]));
        assert!(check_size(&path, 2, 1).unwrap_err().to_string().contains("file_too_large"));
    }

    #[test]
    fn cancelled_replacement_keeps_original_and_removes_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "before").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            atomic_write(&path, b"after", &cancel),
            Err(ToolError::Cancelled(CancelCause::Cancelled))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_gets_the_mode_other_programs_new_files_get() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |name| std::fs::metadata(dir.path().join(name)).unwrap().permissions().mode();
        std::fs::File::create(dir.path().join("plain")).unwrap();
        atomic_write(&dir.path().join("new"), b"x", &CancellationToken::new()).unwrap();
        assert_eq!(mode("new"), mode("plain"));
    }

    #[test]
    fn invalid_targets_fail_without_creating_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        assert!(atomic_write(dir.path(), b"x", &cancel).is_err());
        assert!(atomic_write(&dir.path().join("missing/file"), b"x", &cancel).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn replacement_preserves_owner_group_mode_but_not_hard_link_identity() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let link = dir.path().join("hard-link");
        std::fs::write(&path, "before").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        let before = std::fs::metadata(&path).unwrap();
        atomic_write(&path, b"after", &CancellationToken::new()).unwrap();
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (after.uid(), after.gid(), after.mode() & 0o7777),
            (before.uid(), before.gid(), before.mode() & 0o7777)
        );
        assert_ne!(after.ino(), before.ino());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "before");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn set_id_targets_are_rejected_without_changing_contents_or_mode() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        for mode in [0o4755, 0o2755] {
            std::fs::write(&path, "before").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let before = std::fs::metadata(&path).unwrap();
            assert!(
                atomic_write(&path, b"after", &CancellationToken::new())
                    .unwrap_err()
                    .to_string()
                    .contains("unsupported_file_mode")
            );
            let after = std::fs::metadata(&path).unwrap();
            assert_eq!((after.ino(), after.mode()), (before.ino(), before.mode()));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn privileged_owner_restoration_and_unprivileged_failure() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::chown;
        use std::os::unix::process::CommandExt;
        // Restoring a different owner requires root; skip where unavailable.
        // SAFETY: querying the effective UID has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "before").unwrap();
        chown(&path, Some(12345), Some(12345)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        atomic_write(&path, b"after", &CancellationToken::new()).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (metadata.uid(), metadata.gid(), metadata.mode() & 0o7777),
            (12345, 12345, 0o666)
        );
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "filesystem::tests::ownership_failure_child", "--nocapture"])
            .env("HARNESS_OWNERSHIP_TEST_DIR", dir.path())
            .uid(65534)
            .gid(65534)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), metadata.ino());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn writable_directory_does_not_override_target_write_denial() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "before").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let before = std::fs::metadata(&path).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "filesystem::tests::write_denial_child", "--nocapture"])
            .env("HARNESS_WRITE_DENIAL_TEST_DIR", dir.path());
        // SAFETY: querying the effective UID has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            child.uid(65534).gid(65534);
        }
        assert!(child.status().unwrap().success());
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!((after.ino(), after.mode()), (before.ino(), before.mode()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_denial_child() {
        let Some(dir) = std::env::var_os("HARNESS_WRITE_DENIAL_TEST_DIR") else {
            return;
        };
        // SAFETY: querying the effective UID has no preconditions.
        assert_ne!(unsafe { libc::geteuid() }, 0);
        let dir = PathBuf::from(dir);
        tempfile::NamedTempFile::new_in(&dir).unwrap().close().unwrap();
        let error =
            atomic_write(&dir.join("file"), b"after", &CancellationToken::new()).unwrap_err();
        assert!(error.to_string().contains("open"), "{error}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ownership_failure_child() {
        let Some(dir) = std::env::var_os("HARNESS_OWNERSHIP_TEST_DIR") else {
            return;
        };
        // SAFETY: querying the effective UID has no preconditions.
        assert_eq!(unsafe { libc::geteuid() }, 65534);
        let error = atomic_write(
            &PathBuf::from(dir).join("file"),
            b"forbidden replacement",
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("preserve ownership"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_worker_retains_lock_and_waiters_can_cancel() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first = tokio::spawn(mutate(CancellationToken::new(), move |_| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        }));
        entered_rx.await.unwrap();
        first.abort();
        let _ = first.await;
        let cancelled = CancellationToken::new();
        let waiter_cancel = cancelled.clone();
        let waiter = tokio::spawn(mutate::<()>(waiter_cancel, |_| panic!("cancelled waiter ran")));
        cancelled.cancel();
        assert!(matches!(waiter.await.unwrap(), Err(ToolError::Cancelled(CancelCause::Cancelled))));
        let mut next = std::pin::pin!(mutate(CancellationToken::new(), |_| Ok(())));
        assert!(futures::poll!(&mut next).is_pending(), "the abandoned worker released the lock");
        release_tx.send(()).unwrap();
        next.await.unwrap();
    }
}
