//! The sub-agents of a tool call, which the call finds again when a resumed agent runs it again.

use std::sync::Arc;

use futures::TryStreamExt;
use uuid::Uuid;

use crate::agent::Agent;
use crate::content::Message;
use crate::cx::Cx;
use crate::error::CancelCause;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::error::Result;
use crate::event::RunEnd;
use crate::event::RunFailure;
use crate::foreign;
use crate::id::AgentId;
use crate::journal::Journal;
use crate::journal::Record;
use crate::journal::history;
use crate::journal::journal_error;
use crate::spawn::Lifetime;
use crate::spawn::ResumeBuilder;
use crate::spawn::Started;
use crate::subscription::Event;

/// How often a call reads its sub-agent again after another runtime wrote to it meanwhile.
const TRIES: usize = 4;

/// The id of the sub-agent `key` of the call `call` that agent `parent` made in its turn `turn`.
///
/// Journals hold these ids, so the same arguments must give the same id in every version.
pub(crate) fn call_agent_id(parent: AgentId, turn: u32, call: &str, key: &str) -> AgentId {
    let length = call.len() as u64;
    let parts = [&turn.to_be_bytes()[..], &length.to_be_bytes(), call.as_bytes(), key.as_bytes()];
    Uuid::new_v5(&parent.uuid(), &parts.concat()).into()
}

/// How a sub-agent ended.
#[derive(Clone, Debug)]
pub struct Ended {
    /// The sub-agent.
    pub agent: AgentId,
    /// The message its policy returned, or why it failed.
    pub result: Result<Arc<Message>, RunFailure>,
    /// Its history.
    pub history: Vec<Arc<Message>>,
}

impl Ended {
    /// How the last run of `agent` ended, by its `records`, unless its work has not: it was stopped
    /// or lost to its journal, or runs.
    pub(crate) fn of(agent: AgentId, records: &[Record]) -> Result<Option<Self>> {
        let end = records.iter().rev().find_map(|record| match &*record.event {
            Event::AgentSpawned(_) | Event::ContextCheckpoint(_) => Some(None),
            Event::AgentFinished(finished) => Some(Some(finished.end())),
            _ => None,
        });
        let result = match end.flatten() {
            Some(RunEnd::Done(message)) => Ok(message),
            Some(RunEnd::Failed(failure)) => Err(failure),
            Some(RunEnd::Stopped(_) | RunEnd::Lost(_)) | None => return Ok(None),
        };
        Ok(Some(Self { agent, result, history: history(records.iter().cloned())? }))
    }

    /// The same of agent `agent` in `journal`.
    pub(crate) async fn read(journal: &dyn Journal, agent: AgentId) -> Result<Option<Self>> {
        let records: Vec<_> =
            journal.load_resume(agent).try_collect().await.map_err(journal_error)?;
        Self::of(agent, &records)
    }
}

/// Builder for running a sub-agent of a tool call. Constructed by
/// [`Cx::call_agent`](crate::Cx::call_agent). Say with [`prompt`](Self::prompt) and
/// [`seed`](Self::seed) what its history starts with, then [`run`](Self::run) it.
pub struct CallAgentBuilder<'a> {
    cx: &'a Cx,
    id: AgentId,
    agent: Agent,
    seed: Vec<Arc<Message>>,
}

impl<'a> CallAgentBuilder<'a> {
    pub(crate) fn new(cx: &'a Cx, id: AgentId, agent: Agent) -> Self {
        Self { cx, id, agent, seed: Vec::new() }
    }

    /// The sub-agent's id, which it has before it is started.
    pub fn id(&self) -> AgentId {
        self.id
    }

    /// Append a user message built from `prompt` to the seed. A sub-agent that was started before
    /// has its seed already, and this one is not used.
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.seed.push(Arc::new(Message::user(prompt)));
        self
    }

    /// Append `messages` to the seed, as [`prompt`](Self::prompt) does.
    pub fn seed(mut self, messages: Vec<Arc<Message>>) -> Self {
        self.seed.extend(messages);
        self
    }

    /// Run the sub-agent until it ends, and return how it did. One that an earlier run of the call
    /// started is resumed, and one that has ended, with a message or a failure, is not run again:
    /// this returns what the journal says of it.
    ///
    /// If the agent [keeps parked calls](Agent::keep_parked_calls), the call is
    /// [parked](Cx::parked) meanwhile, and a shutdown or a crash then leaves it to be run again.
    /// One stopped after this returns and before its result is journaled is not run again, so
    /// have the tool [recover](crate::Tool::recover) it with
    /// [`UnansweredCall::ended`](crate::UnansweredCall::ended). A call that runs several
    /// sub-agents, at once or in turn, parks once around [`run_unparked`](Self::run_unparked)
    /// of them all.
    ///
    /// Fails, rather than returning an [`Ended`], if the sub-agent could not be started or was
    /// stopped before it ended: as [`ResumeBuilder::execute`] and [`Cx::parked`] do, and with
    /// [`Error::Cancelled`] or [`Error::ShutDown`] if it was cancelled or shut down, which the end
    /// of the call does too. A sub-agent stopped so goes on when the call runs again.
    ///
    /// If the sub-agent is lost to its journal, or cannot be read from it, this fails with that
    /// [`Error::Journal`] or [`Error::HeldElsewhere`], and so does the calling agent at its next
    /// write: what the tool returns then is not journaled, and the call stays unanswered. So no
    /// tool has to tell an outage of the journal from an answer, and whoever runs the root agent
    /// resumes it ([`RunEnd::Lost`]), which goes on with the sub-agent if the call is parked.
    pub async fn run(self) -> Result<Ended> {
        let cx = self.cx;
        match cx.keeps_parked() {
            true => cx.parked(self.run_unparked()).await?,
            false => self.run_unparked().await,
        }
    }

    /// The same as [`run`](Self::run), without parking the call, as for several sub-agents:
    ///
    /// ```
    /// # use harness_core::{Agent, Cx, Ended, Result};
    /// async fn both(cx: &Cx, writer: Agent, critic: Agent) -> Result<(Ended, Ended)> {
    ///     let writes = cx.call_agent("writer", writer).prompt("Write it.");
    ///     let judges = cx.call_agent("critic", critic).prompt("Say what it needs.");
    ///     cx.parked(async { futures::try_join!(writes.run_unparked(), judges.run_unparked()) })
    ///         .await?
    /// }
    /// ```
    pub async fn run_unparked(self) -> Result<Ended> {
        let (cx, id) = (self.cx, self.id);
        match self.until_it_ends().await {
            Err(error @ (Error::Journal(_) | Error::HeldElsewhere(_))) => {
                let lost = match &error {
                    Error::Journal(why) => {
                        Error::Journal(format!("sub-agent {id} was lost: {why}"))
                    }
                    _ => error.clone(),
                };
                match cx.driver().lose_sub_agent(lost) {
                    Ok(()) => Err(error),
                    Err(cause) => Err(CancelCause::from(cause).into()),
                }
            }
            result => result,
        }
    }

    async fn until_it_ends(self) -> Result<Ended> {
        let Self { cx, id, agent, seed } = self;
        if !cx.is_tool_call() {
            return Err(Error::InvalidSpawn("only a tool call has sub-agents of its own".into()));
        }
        let mut tries = 1;
        let handle = loop {
            let resume = ResumeBuilder::sub_agent(cx, id, agent.clone(), Lifetime::Call);
            match resume.or_spawn(seed.clone()).start(true).await {
                Ok(Started::Runs(handle)) => break handle,
                Ok(Started::Ended(ended)) => return Ok(ended),
                Err(Error::StaleResume(_)) if tries < TRIES => tries += 1,
                Err(error) => return Err(error),
            }
        };
        let result = match handle.join().await {
            Ok(message) => Ok(message),
            Err(error) => match handle.stop_cause() {
                Some(cause) => return Err(cause.into()),
                None if error.kind() == ErrorKind::Journal => return Err(error),
                None => Err(RunFailure { error: foreign::text(&error), kind: Some(error.kind()) }),
            },
        };
        Ok(Ended { agent: id, result, history: handle.snapshot().history.clone() })
    }
}
