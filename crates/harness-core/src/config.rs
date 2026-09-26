use std::num::NonZeroUsize;

/// Runtime-wide settings, installed with [`HarnessBuilder::config`](crate::HarnessBuilder::config).
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    /// Tool calls one [`Session::dispatch`](crate::Session::dispatch) runs at once. The limit is
    /// per dispatch: agents dispatching concurrently each get this many. Default 16.
    pub max_tool_concurrency: NonZeroUsize,
    /// Events each observer may have queued before the oldest is dropped and the observer is sent
    /// an [`ObserverLagged`](crate::ObserverLagged). Default 256.
    pub observer_queue_capacity: NonZeroUsize,
    /// Events a [`Harness::subscribe`](crate::Harness::subscribe) receiver may fall behind before
    /// it lags. Default 1024.
    pub broadcast_capacity: NonZeroUsize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
            observer_queue_capacity: NonZeroUsize::new(256).unwrap(),
            broadcast_capacity: NonZeroUsize::new(1024).unwrap(),
        }
    }
}
