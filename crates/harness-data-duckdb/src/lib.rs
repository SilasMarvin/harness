//! Native DuckDB access for trusted callers. All operations on clones of a handle are
//! serialized; each blocking operation owns a prepared connection to the same instance.

mod engine;
mod migrations;
mod paths;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub use duckdb;
use duckdb::Connection;
use duckdb::InterruptHandle;
pub use migrations::Migration;
use parking_lot::Mutex;
pub use paths::Config;
use tokio::sync::Notify;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid data configuration: {0}")]
    Configuration(String),
    #[error("invalid data generation: {0}")]
    Generation(String),
    #[error("incompatible DuckDB installation: {0}")]
    Compatibility(String),
    #[error("invalid schema migration: {0}")]
    Migration(String),
    #[error("data access is shut down")]
    ShutDown,
    #[error("native operation was cancelled")]
    Cancelled,
    #[error("operation left an unfinished transaction; it was rolled back")]
    UnfinishedTransaction,
    #[error("operation failed: {operation}; transaction cleanup failed: {cleanup}")]
    Cleanup { operation: Box<Error>, cleanup: duckdb::Error },
    #[error(transparent)]
    DuckDb(#[from] duckdb::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Eq, PartialEq)]
enum OpenMode {
    Initialize,
    Migrate,
    Current,
}

struct State {
    closed: bool,
    active: usize,
}

struct Inner {
    owner: Mutex<Option<engine::Engine>>,
    gate: Arc<Semaphore>,
    state: Mutex<State>,
    drained: Notify,
}

/// A shared, single logical writer for one local generation.
/// Register this handle with `HarnessBuilder::extension` and retrieve it through `Cx::get`.
#[derive(Clone)]
pub struct DataAccess {
    inner: Arc<Inner>,
}

impl DataAccess {
    /// Initialize a fresh generation inside an existing root. A failure after attachment
    /// can leave an incomplete generation; inspect or discard that generation explicitly.
    pub async fn initialize(config: Config, migrations: &[Migration<'_>]) -> Result<Self> {
        Self::create(config, migrations, OpenMode::Initialize).await
    }

    /// Open a completed generation and apply pending migrations atomically in `history`.
    /// Requires the root marker and catalog identity to match the configured generation.
    pub async fn open(config: Config, migrations: &[Migration<'_>]) -> Result<Self> {
        Self::create(config, migrations, OpenMode::Migrate).await
    }

    /// Open a completed generation only if every supplied migration is already applied.
    /// This factory never migrates schema. Native connection closures remain trusted SQL.
    pub async fn open_current(config: Config, migrations: &[Migration<'_>]) -> Result<Self> {
        Self::create(config, migrations, OpenMode::Current).await
    }

    async fn create(config: Config, migrations: &[Migration<'_>], mode: OpenMode) -> Result<Self> {
        let migrations = migrations::prepare(migrations)?;
        let connection =
            tokio::task::spawn_blocking(move || engine::open(&config, &migrations, mode)).await??;
        Ok(Self {
            inner: Arc::new(Inner {
                owner: Mutex::new(Some(connection)),
                gate: Arc::new(Semaphore::new(1)),
                state: Mutex::new(State { closed: false, active: 0 }),
                drained: Notify::new(),
            }),
        })
    }

    /// Run trusted synchronous work on its own cloned connection. Queue admission is
    /// bounded to one active operation; callers should bound the number of pending tasks.
    /// Dropping this future requests SQL interruption. The admitted work still drains.
    /// Transactions must end within the closure. Do not retain or return cloned native
    /// connections or handles; shutdown can only drain work owned by this accessor.
    /// Native SQL is unconfined.
    pub async fn with_connection<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.inner.gate.clone().acquire_owned().await.map_err(|_| Error::ShutDown)?;
        {
            let mut state = self.inner.state.lock();
            if state.closed {
                return Err(Error::ShutDown);
            }
            state.active += 1;
        }
        let admission = Admission { inner: self.inner.clone(), _permit: permit };
        let cancellation = Arc::new(Cancellation {
            cancelled: AtomicBool::new(false),
            interrupt: Mutex::new(None),
        });
        let mut guard = CancelOnDrop { cancellation: cancellation.clone(), armed: true };
        let result = tokio::task::spawn_blocking(move || {
            let admission = admission;
            let mut connection = admission
                .inner
                .owner
                .lock()
                .as_ref()
                .ok_or(Error::ShutDown)?
                .connection
                .try_clone()?;
            *cancellation.interrupt.lock() = Some(connection.interrupt_handle());
            let result = if cancellation.cancelled.load(Ordering::Acquire) {
                Err(Error::Cancelled)
            } else {
                let result = operation(&mut connection);
                // duckdb 1.10505.0 reports autocommit as a constant. BEGIN probes the
                // real transaction state; either branch ends with an explicit rollback.
                let clean = connection.execute_batch("BEGIN TRANSACTION").is_ok();
                match (result, connection.execute_batch("ROLLBACK")) {
                    (Err(operation), Err(cleanup)) => {
                        Err(Error::Cleanup { operation: Box::new(operation), cleanup })
                    }
                    (Err(operation), Ok(())) => Err(operation),
                    (Ok(_), Err(cleanup)) => Err(cleanup.into()),
                    (Ok(value), Ok(())) if clean => Ok(value),
                    (Ok(_), Ok(())) => Err(Error::UnfinishedTransaction),
                }
            };
            cancellation.interrupt.lock().take();
            drop(connection);
            drop(admission);
            result
        })
        .await;
        guard.armed = false;
        result?
    }

    /// Reject pending and future work, drain admitted work, then release the instance.
    /// Idempotent across handle clones. Does not cancel an active operation.
    pub async fn shutdown(&self) {
        self.inner.state.lock().closed = true;
        self.inner.gate.close();
        loop {
            let notified = self.inner.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.state.lock().active == 0 {
                break;
            }
            notified.await;
        }
        self.inner.owner.lock().take();
    }
}

struct Admission {
    inner: Arc<Inner>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.inner.state.lock().active -= 1;
        self.inner.drained.notify_waiters();
    }
}

struct Cancellation {
    cancelled: AtomicBool,
    interrupt: Mutex<Option<Arc<InterruptHandle>>>,
}

struct CancelOnDrop {
    cancellation: Arc<Cancellation>,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancelled.store(true, Ordering::Release);
            if let Some(interrupt) = self.cancellation.interrupt.lock().as_ref() {
                interrupt.interrupt();
            }
        }
    }
}
