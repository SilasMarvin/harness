//! `ModelCall` middleware that retries transient provider failures.

use std::num::NonZeroU32;
use std::time::Duration;

use async_trait::async_trait;
use harness_core::Error;
use harness_core::Outcome;
use harness_core::Result;
use harness_core::middleware::Middleware;
use harness_core::middleware::ModelCall;
use harness_core::middleware::ModelCallReq;
use harness_core::middleware::Next;

/// Retries a model call that fails with a [retryable](harness_core::ProviderError::is_retryable)
/// provider error, up to `max_attempts` attempts in all, waiting between attempts with exponential
/// backoff: `initial_backoff`, then twice that, and so on, never more than `max_backoff`. Any other
/// error, and the last attempt's error, is returned as is. A cancel during the wait fails the call
/// with [`Error::Cancelled`].
///
/// Each retry runs the rest of the chain again, so layer it outside middleware that should see
/// every attempt and inside middleware that should see the call once. A fallback to another
/// provider belongs outside it, so the primary is retried before the fallback is tried, and not
/// tried again on every retry. The model terminal reports each attempt with a
/// [`ModelAttemptStarted`](harness_core::event::ModelAttemptStarted) event, so subscribers can
/// discard text streamed by a failed one.
#[derive(Debug, Clone)]
pub struct Retry {
    max_attempts: NonZeroU32,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl Retry {
    /// Make at most `max_attempts` attempts in all, waiting `initial_backoff` before the first
    /// retry and doubling the wait for each later one up to `max_backoff`.
    pub fn new(max_attempts: NonZeroU32, initial_backoff: Duration, max_backoff: Duration) -> Self {
        Self { max_attempts, initial_backoff, max_backoff }
    }

    fn delay(&self, retry: u32) -> Duration {
        let factor = 2u32.saturating_pow(retry.saturating_sub(1));
        self.initial_backoff.saturating_mul(factor).min(self.max_backoff)
    }
}

#[async_trait]
impl Middleware<ModelCall> for Retry {
    async fn handle(&self, req: ModelCallReq, next: Next<ModelCall>) -> Result<Outcome> {
        let cancel = req.cx.cancel_token();
        let mut attempt = 1;
        loop {
            match next.clone().run(req.clone()).await {
                Err(Error::Provider(e))
                    if e.is_retryable() && attempt < self.max_attempts.get() =>
                {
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
        let retry = Retry::new(
            NonZeroU32::new(10).unwrap(),
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        let delays: Vec<u128> = (1..=5).map(|r| retry.delay(r).as_millis()).collect();
        assert_eq!(delays, [100, 200, 400, 500, 500]);
    }
}
