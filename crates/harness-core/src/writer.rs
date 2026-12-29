use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;

use crate::content::Message;
use crate::error::CancelCause;
use crate::error::Error;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::harness::RuntimeShared;
use crate::harness::panic_message;
use crate::id::AgentId;
use crate::subscription::Event;

/// The single path for one agent's durable events. Each write holds the agent's lock from the
/// journal append through the hand-off to subscribers, so the journal and every subscription see
/// the agent's events in the same order even when its tools record concurrently. Clones share it.
#[derive(Clone)]
pub(crate) struct Writer {
    state: Arc<tokio::sync::Mutex<WriteState>>,
}

#[derive(Default)]
struct WriteState {
    finished: bool,
    /// The first failed write's error, kept even when its caller stopped waiting for it.
    failure: Option<Error>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self { state: Arc::new(tokio::sync::Mutex::new(WriteState::default())) }
    }

    /// Journal durable `events`, then emit them to subscribers. Fails with [`Error::Closed`] once
    /// the agent has finished; a journal failure is an [`Error::Journal`], or
    /// [`Error::AlreadyJournaled`] or [`Error::StaleResume`] when the journal refuses the agent's
    /// spawn. After one write has failed, every later write fails with that error, so nothing is
    /// journaled after a gap but the agent's `AgentFinished`.
    pub(crate) async fn record(&self, rt: &RuntimeShared, events: Vec<Arc<Event>>) -> Result<()> {
        let state = self.state.clone().lock_owned().await;
        if state.finished {
            return Err(Error::Closed);
        }
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        Self::write(rt, state, events).await
    }

    /// Record the agent's `AgentFinished`. Every later write fails with [`Error::Closed`], even if
    /// this one fails.
    pub(crate) async fn finish(
        &self,
        rt: &RuntimeShared,
        agent: AgentId,
        cancel_cause: Option<CancelCause>,
        result: Result<Arc<Message>>,
    ) -> Result<Arc<Message>> {
        let mut state = self.state.clone().lock_owned().await;
        if state.finished {
            return Err(Error::Closed);
        }
        state.finished = true;
        // After a failed write the agent's journal is incomplete, so it cannot finish
        // successfully. A journal error the policy returns follows from that failure.
        let result = match (&state.failure, result) {
            (Some(failure), Err(error)) if !matches!(error, Error::Journal(_)) => {
                Err(Error::Journal(format!("{failure} (the agent had failed: {error})")))
            }
            (Some(failure), _) => Err(failure.clone()),
            (None, result) => result,
        };
        let message = result.as_ref().ok().cloned();
        let error = result.as_ref().err().map(ToString::to_string);
        let finished = AgentFinished { agent, message, error: error.clone(), cancel_cause };
        match Self::write(rt, state, vec![Arc::new(finished.into())]).await {
            Ok(()) => result,
            Err(Error::Journal(e)) => Err(Error::Journal(match error {
                Some(agent_error) => format!("{e} (the agent had failed: {agent_error})"),
                None => e,
            })),
            Err(e) => Err(e),
        }
    }

    async fn write(
        rt: &RuntimeShared,
        mut state: tokio::sync::OwnedMutexGuard<WriteState>,
        events: Vec<Arc<Event>>,
    ) -> Result<()> {
        let journal = rt.journal();
        let bus = rt.events.clone();
        // Runs to completion even if the caller is dropped, so an event that reaches the journal
        // always reaches subscribers too, and the lock is held until it has.
        let write = rt.tasks.track_future(async move {
            let result = AssertUnwindSafe(async { journal.append(&events).await })
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| {
                    Err(Error::Journal(format!(
                        "journal write panicked: {}",
                        panic_message(&panic)
                    )))
                })
                .map_err(|e| match e {
                    Error::Journal(_) | Error::AlreadyJournaled(_) | Error::StaleResume(_) => e,
                    other => Error::Journal(other.to_string()),
                });
            if let Err(error) = result {
                state.failure.get_or_insert_with(|| error.clone());
                return Err(error);
            }
            for ev in events {
                bus.emit(ev);
            }
            Ok(())
        });
        let written = crate::executor::spawn(&**rt.executor(), write).await;
        written.map_err(|_| Error::Journal("the journal write's task did not finish".into()))?
    }
}
