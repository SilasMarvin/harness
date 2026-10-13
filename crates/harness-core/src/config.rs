use std::num::NonZeroUsize;

/// Runtime-wide settings, installed with [`HarnessBuilder::config`](crate::HarnessBuilder::config).
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    /// Tool calls one [`Session::dispatch`](crate::Session::dispatch) runs at once. The limit is
    /// per dispatch: agents dispatching concurrently each get this many. Default 16.
    pub max_tool_concurrency: NonZeroUsize,
    /// Events each [`Events`](crate::Events) subscription may have queued before one is dropped
    /// and the subscription is sent an [`ObserverLagged`](crate::ObserverLagged). Default 1024.
    pub subscription_capacity: NonZeroUsize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_tool_concurrency: NonZeroUsize::new(16).unwrap(),
            subscription_capacity: NonZeroUsize::new(1024).unwrap(),
        }
    }
}
