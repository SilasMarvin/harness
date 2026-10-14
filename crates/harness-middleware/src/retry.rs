//! `ModelCall` middleware that retries transient provider failures.

use std::time::Duration;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Middleware;
use harness_core::ModelCall;
use harness_core::ModelCallReq;
use harness_core::Next;
use harness_core::Outcome;
use harness_core::Result;

/// Retries a model call that fails with a [retryable](harness_core::ProviderError::retryable)
/// provider error, up to `max_attempts` attempts in all, waiting between attempts with exponential
/// backoff: `initial_backoff`, then twice that, and so on, never more than `max_backoff`. Any other
/// error, and the last attempt's error, is returned as is. A cancel during the wait fails the call
/// with [`Error::Cancelled`].
///
/// Each retry runs the rest of the chain again, so layer it outside middleware that should see
/// every attempt and inside middleware that should see the call once. A fallback to another
/// provider belongs outside it, so the primary is retried before the fallback is tried, and not
/// tried again on every retry. The model terminal reports each attempt with a
/// [`ModelAttemptStarted`](harness_core::ModelAttemptStarted) event, so subscribers can discard
/// text streamed by a failed one.
#[derive(Debug, Clone)]
pub struct Retry {
    max_attempts: u32,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl Retry {
    /// Make at most 3 attempts, backing off from 1 second up to 30 seconds.
    pub fn new() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }

    /// Make at most `max` attempts in all. Fewer than one is treated as one.
    pub fn max_attempts(mut self, max: u32) -> Self {
        self.max_attempts = max.max(1);
        self
    }

    /// Wait `initial` before the first retry, doubling for each later one up to `max`.
    pub fn backoff(mut self, initial: Duration, max: Duration) -> Self {
        self.initial_backoff = initial;
        self.max_backoff = max;
        self
    }

    fn delay(&self, retry: u32) -> Duration {
        let factor = 2u32.saturating_pow(retry.saturating_sub(1));
        self.initial_backoff.saturating_mul(factor).min(self.max_backoff)
    }
}

impl Default for Retry {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Middleware<ModelCall> for Retry {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let cancel = req.cx.cancel_token();
        let mut attempt = 1;
        loop {
            match next.clone().run(req.clone()).await {
                Err(Error::Provider(e)) if e.retryable() && attempt < self.max_attempts => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(Error::Cancelled),
                        _ = tokio::time::sleep(self.delay(attempt)) => {}
                    }
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let retry = Retry::new()
            .max_attempts(10)
            .backoff(Duration::from_millis(100), Duration::from_millis(500));
        let delays: Vec<u128> = (1..=5).map(|r| retry.delay(r).as_millis()).collect();
        assert_eq!(delays, [100, 200, 400, 500, 500]);
    }
}
