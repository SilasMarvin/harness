use std::fmt;
use std::time::Duration;

use tokio::time::Instant;

use crate::error::Failure;
use crate::error::describe;

const FIRST_PAUSE: Duration = Duration::from_millis(20);
const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// Why there is no result.
pub(crate) enum Expired {
    /// Another attempt would fail too.
    Failed(Failure),
    /// The deadline passed. Shows the last attempt's failure, if one failed.
    Late(LastFailure),
}

pub(crate) struct LastFailure(Option<String>);

impl fmt::Display for LastFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(failure) => write!(f, " (last failure: {failure})"),
            None => Ok(()),
        }
    }
}

/// Makes `attempt`s, with growing pauses between them, until one succeeds or fails for good.
/// Drops the one that runs at `deadline`.
pub(crate) async fn until<T, F: Future<Output = Result<T, Failure>>>(
    deadline: Instant,
    attempt: impl Fn() -> F,
) -> Result<T, Expired> {
    let mut last = LastFailure(None);
    let attempts = async {
        let mut pause = FIRST_PAUSE;
        loop {
            match attempt().await {
                Err(failure) if failure.is_transient() => {
                    if let Failure::Database(e) = &failure {
                        last = LastFailure(Some(describe(e)));
                    }
                }
                done => return done,
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    };
    match tokio::time::timeout_at(deadline, attempts).await {
        Ok(done) => done.map_err(Expired::Failed),
        Err(_) => Err(Expired::Late(last)),
    }
}
