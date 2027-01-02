//! How the last run of an agent stands, as its records say.

use futures::TryStreamExt;
use futures::stream::BoxStream;

use crate::error::Result;
use crate::event::RunEnd;
use crate::journal::Record;
use crate::subscription::Event;

/// How the last run of an agent stands in the journal, as
/// [`Journal::last_run`](crate::Journal::last_run) says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LastRun {
    /// It has not ended: the agent runs, here or in another process, or its process stopped before
    /// the run ended.
    Open,
    /// It ended so.
    Ended(RunEnd),
}

impl LastRun {
    /// Whether the agent has work that a resume goes on with: its last run is open, or was
    /// [cut short](RunEnd::has_work_left). An open run may have been waiting for input or have been
    /// [interrupted](crate::Interrupt::Stopped), and the policy then finds nothing to do.
    pub fn has_work_left(&self) -> bool {
        match self {
            LastRun::Open => true,
            LastRun::Ended(end) => end.has_work_left(),
        }
    }

    /// What `event` says of the run of its agent, if anything. The last event of an agent that says
    /// something tells how its last run stands, except that an end with no start before it is of no
    /// run: a start that could not be journaled leaves one.
    ///
    /// For a [`Journal`](crate::Journal) that keeps the answer as it appends.
    pub fn told_by(event: &Event) -> Option<Self> {
        match event {
            Event::AgentSpawned(_) | Event::ContextCheckpoint(_) => Some(LastRun::Open),
            Event::AgentFinished(finished) => Some(LastRun::Ended(finished.end())),
            _ => None,
        }
    }

    /// The same of an agent whose `records` these are, as [`Journal::load`](crate::Journal::load)
    /// or [`Journal::load_resume`](crate::Journal::load_resume) returns them.
    pub(crate) fn of(records: &[Record]) -> Option<Self> {
        let mut back = Back::default();
        records.iter().rev().find_map(|record| back.read(&record.event))
    }

    /// The same of an agent whose records `back` yields, newest first. Reads no more of them than
    /// it needs.
    pub(crate) async fn read(
        back: &mut BoxStream<'static, Result<Record>>,
    ) -> Result<Option<Self>> {
        let mut read = Back::default();
        while let Some(record) = back.try_next().await? {
            if let Some(run) = read.read(&record.event) {
                return Ok(Some(run));
            }
        }
        Ok(None)
    }
}

/// Finds how the last run stands from an agent's events, newest first.
#[derive(Default)]
struct Back {
    /// How the run ended, if it is one.
    end: Option<RunEnd>,
}

impl Back {
    fn read(&mut self, event: &Event) -> Option<LastRun> {
        match (LastRun::told_by(event), self.end.take()) {
            (Some(LastRun::Ended(end)), later) => {
                self.end = Some(later.unwrap_or(end));
                None
            }
            // Whatever else an agent's records hold follows a start.
            (_, Some(end)) => Some(LastRun::Ended(end)),
            (told, None) => told,
        }
    }
}

/// Whether the agent whose records `back` yields, newest first, has work left and ran under the
/// runtime.
pub(crate) async fn is_left(mut back: BoxStream<'static, Result<Record>>) -> Result<bool> {
    let mut read = Back::default();
    let mut run = None;
    while let Some(record) = back.try_next().await? {
        if run.is_none() {
            run = read.read(&record.event);
        }
        match &run {
            Some(run) if !run.has_work_left() => return Ok(false),
            Some(_) => {}
            None => continue,
        }
        if let Event::AgentSpawned(spawned) = &*record.event {
            return Ok(spawned.is_detached());
        }
    }
    Ok(false)
}
