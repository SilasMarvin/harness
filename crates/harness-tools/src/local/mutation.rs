use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;

use tokio_util::sync::CancellationToken;

use super::paths;

#[derive(Default)]
struct MutationQueues {
    registration: tokio::sync::Mutex<()>,
    queues: Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>,
}
fn mutation_queues() -> &'static MutationQueues {
    static QUEUES: OnceLock<MutationQueues> = OnceLock::new();
    QUEUES.get_or_init(MutationQueues::default)
}

// The caller moves this guard into its blocking worker so dropping the call cannot
// release a file while an uncancellable filesystem operation is still running.
pub(super) async fn lock(
    absolute: &Path,
    cancel: &CancellationToken,
) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    let registration = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("Operation aborted".into()),
        guard = mutation_queues().registration.lock() => guard,
    };
    let canonical = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("Operation aborted".into()),
        result = tokio::fs::canonicalize(absolute) => result,
    };
    let key = match canonical {
        Ok(p) => p,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            absolute.to_path_buf()
        }
        Err(e) => return Err(paths::io_error(&e, "realpath", absolute)),
    };
    let queue = {
        let mut queues = mutation_queues().queues.lock().map_err(|e| e.to_string())?;
        queues.retain(|_, v| v.strong_count() > 0);
        let queue = queues
            .get(&key)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
        queues.insert(key, Arc::downgrade(&queue));
        queue
    };
    // Register lock acquisition before allowing another same-file operation to enqueue.
    let queued = queue.lock_owned();
    tokio::pin!(queued);
    let immediate = std::future::poll_fn(|cx| {
        use std::future::Future;
        std::task::Poll::Ready(match queued.as_mut().poll(cx) {
            std::task::Poll::Ready(guard) => Some(guard),
            std::task::Poll::Pending => None,
        })
    })
    .await;
    drop(registration);
    let guard = match immediate {
        Some(guard) => guard,
        None => tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("Operation aborted".into()),
            guard = queued => guard,
        },
    };
    Ok(guard)
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn aliases_share_ownership_and_waiters_can_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let alias = dir.path().join("alias");
        std::fs::write(&path, "original").unwrap();
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let owner = lock(&path, &CancellationToken::new()).await.unwrap();
        let cancel = CancellationToken::new();
        let waiting = lock(&alias, &cancel);
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());
        cancel.cancel();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap_err(),
            "Operation aborted"
        );
        // A cancelled waiter cannot remove the owner's queue or block the next call.
        let next_cancel = CancellationToken::new();
        let next = lock(&alias, &next_cancel);
        tokio::pin!(next);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut next).await.is_err());
        drop(owner);
        tokio::time::timeout(Duration::from_secs(1), next).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dropped_join_handle_keeps_worker_file_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "original").unwrap();
        let owner = lock(&path, &CancellationToken::new()).await.unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        let worker_path = path.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let _owner = owner;
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            std::fs::write(worker_path, "settled").unwrap();
            let _ = finished.send(());
        });
        drop(worker);
        let cancel = CancellationToken::new();
        let next = lock(&path, &cancel);
        tokio::pin!(next);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut next).await.is_err());
        release.send(()).unwrap();
        done.await.unwrap();
        let _next = tokio::time::timeout(Duration::from_secs(1), next).await.unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "settled");
    }
}
