use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use harness_kernel::Entry;
use serde::Deserialize;
use serde::Serialize;

use crate::Error;
use crate::content::Message;
use crate::error::CancelCause;
use crate::error::ErrorKind;
use crate::event::ContextCheckpoint;
use crate::event::CustomEvent;
use crate::foreign;
use crate::id::AgentId;
use crate::provider::AgentUsage;
use crate::provider::StopReason;
use crate::provider::Usage;
use crate::session::LastReply;
use crate::session::Outcome;
use crate::shape::Ids;
use crate::shape::broken;
use crate::subscription::Event;

/// One journaled event. The journal assigns `seq` and `ts_millis` when it appends the event.
///
/// An unknown event tag loads as [`Event::Unknown`]; any other malformed record is an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Position in the journal: opaque and increasing within one journal, possibly with gaps,
    /// from no promised starting value.
    pub seq: u64,
    /// When the event was appended, from [`now_millis`].
    pub ts_millis: u64,
    /// The event.
    pub event: Arc<Event>,
}

impl Record {
    /// The custom event this record holds, as `E`; `None` for any other event, custom events of
    /// another kind included. See [`Custom::parse`](crate::event::Custom::parse).
    pub fn custom<E: CustomEvent>(&self) -> Option<serde_json::Result<E>> {
        match &*self.event {
            Event::Custom(custom) => custom.parse(),
            _ => None,
        }
    }
}

/// Durable storage for agents' durable events, the ones [`Event::is_durable`] lists.
///
/// The runtime appends each durable event when it happens and waits for `append` to return before
/// the agent takes its next step, so an implementation must not return until the events are
/// durable. A failed append fails the agent. Every journaled event belongs to an agent.
///
/// Core never removes records. A backend may offer removal, as `harness-journal-sqlite` does,
/// provided that: sequence numbers are never reused and [`JournalRead::head`] never regresses;
/// an agent is removed whole only once it is finished and not running; and otherwise it removes
/// only `MessageAppended`, `AgentInterrupted` and `ContextCheckpoint` records that precede the
/// agent's newest `ContextCheckpoint`, so `load_resume`, [`history`] and [`is_open`] give the same
/// result before and after. So does [`usage`] if it keeps, of those, each reply that `usage` counts
/// from its `MessageAppended`, and the agent's next record. A stream running during a removal may
/// or may not yield a removed record, and yields every other record as it would have.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Append `events` in order, assigning each the journal's next sequence number. Takes
    /// durable events only (see [`Event::is_durable`]); an implementation may fail with
    /// [`Error::Journal`] for any other. Every event it accepts must load again:
    /// [`Event::to_json`] refuses the ones that would not. Once it returns `Ok`, `load`,
    /// `load_from`, `load_back` and `load_resume` include the events.
    ///
    /// The events are kept together or not at all: whatever stops an append, a failure, a crash
    /// or its future being dropped, the journal then holds all of `events` or none of them. An
    /// implementation says when an append that failed may still have kept them.
    ///
    /// An [`AgentSpawned`](crate::event::AgentSpawned) with `resumed: false` starts a new agent.
    /// When the journal already holds any record of that agent, or an earlier one of `events`
    /// belongs to it, the append fails with [`Error::AlreadyJournaled`] and appends nothing.
    ///
    /// An `AgentSpawned` with [`after`](crate::event::AgentSpawned::after) set resumes an agent
    /// from what was read of it up to that sequence. Unless the agent's newest record is the one
    /// with that sequence, the append fails with [`Error::StaleResume`] and appends nothing. An
    /// earlier one of `events` that belongs to the agent counts as a newer record, and an agent
    /// with no records has no newest one. A resume without `after` is not checked, for a journal
    /// written by hand.
    ///
    /// A journal that several runtimes share may give each agent to one of them. An append it then
    /// refuses because the agent belongs to another fails with [`Error::HeldElsewhere`], and
    /// appends nothing.
    ///
    /// Each check and the append are one step with respect to every other append to the journal:
    /// of two appends starting the same agent, or resuming it after the same record, at most one
    /// succeeds. A journal several processes share must make that hold across them.
    async fn append(&self, events: &[Arc<Event>]) -> Result<(), Error>;

    /// Every record of `agent`, in sequence order.
    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>>;

    /// The records [`load`](Self::load) yields that have a sequence of at least `from_seq`, in
    /// sequence order, from one committed state of the journal, no older than the call.
    ///
    /// It is for a reader that follows one agent. An agent's records are committed in the order of
    /// their sequences, so a reader that goes on from one past the last it read misses none, but
    /// for those a backend removed before it came to them. The default reads every record of
    /// `agent`; a backend that can start at `from_seq` should override it.
    fn load_from(
        &self,
        agent: AgentId,
        from_seq: u64,
    ) -> BoxStream<'static, Result<Record, Error>> {
        use futures::TryStreamExt;
        let records = self.load(agent);
        Box::pin(records.try_filter(move |record| std::future::ready(record.seq >= from_seq)))
    }

    /// The records [`load`](Self::load) yields that have a sequence below `before`, or all of them
    /// for `None`, newest first, from one committed state of the journal, no older than the call:
    /// an append made while the stream is read does not show up in it.
    ///
    /// It is for a reader that shows the end of an agent's history, and earlier parts on request:
    /// it drops the stream when it has enough, and goes on below the last sequence it read. The
    /// default reads every record of `agent` before it yields one; a backend that can start at the
    /// end should override it, and fetch records as the stream is read.
    fn load_back(
        &self,
        agent: AgentId,
        before: Option<u64>,
    ) -> BoxStream<'static, Result<Record, Error>> {
        use futures::TryStreamExt;
        let records = self.load(agent);
        Box::pin(async_stream::try_stream! {
            let mut records: Vec<Record> = records.try_collect().await?;
            while let Some(record) = records.pop() {
                if before.is_none_or(|before| record.seq < before) {
                    yield record;
                }
            }
        })
    }

    /// The records a resume of `agent` reads: its newest context checkpoint, whatever its
    /// version, and every record after it, or every record of `agent` when it has none. The
    /// checkpoint and the records after it come from one committed state of the journal. A reader
    /// that needs records before the checkpoint, such as a policy's own custom events, uses
    /// [`load`](Self::load). The default reads every record of `agent`; a backend that can find
    /// the checkpoint directly may override it.
    fn load_resume(&self, agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        let mut records = self.load(agent);
        Box::pin(async_stream::try_stream! {
            use futures::StreamExt;
            let mut retained = Vec::new();
            while let Some(record) = records.next().await {
                let record = record?;
                if matches!(*record.event, Event::ContextCheckpoint(_)) {
                    retained.clear();
                }
                retained.push(record);
            }
            for record in retained { yield record; }
        })
    }

    /// Every agent with records, in the order of its first record.
    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>>;
}

/// Optional ordered reads across every agent, for a consumer that follows the journal.
pub trait JournalRead: Journal {
    /// Every record with a sequence of at least `from_seq` that has not been removed, in
    /// ascending order, up to the newest record committed when the stream starts. It never yields
    /// an uncommitted record. An implementation fetches records as the stream is read, not the
    /// whole journal at once.
    fn scan(&self, from_seq: u64) -> BoxStream<'static, Result<Record, Error>>;

    /// The highest sequence committed, `None` before the first commit. It never decreases, and
    /// keeps its value when its record is removed. Updates may coalesce, so it is a wakeup: a
    /// reader gets the records themselves from [`scan`](Self::scan). A failure to follow the
    /// head is reported here. A journal several processes share may publish another process's
    /// commits after a polling delay, which it documents.
    fn head(&self) -> tokio::sync::watch::Receiver<Result<Option<u64>, Error>>;

    /// Every record from `from_seq` on, as [`scan`](Self::scan) yields them, then each record as
    /// it is committed, with no gap between the two. A slow consumer loses nothing: the stream
    /// scans from its next sequence when it is read. Dropping the stream stops it; `cancel`
    /// makes it yield [`Error::Cancelled`] once and end, and any other error also ends it.
    fn tail(
        &self,
        from_seq: u64,
        cancel: tokio_util::sync::CancellationToken,
    ) -> BoxStream<'_, Result<Record, Error>> {
        // Subscribe before scanning, so a commit during replay cannot be missed.
        let mut head = self.head();
        Box::pin(async_stream::try_stream! {
            let mut next = from_seq;
            loop {
                let observed = head.borrow_and_update().clone();
                let observed = observed?;
                let mut scan = self.scan(next);
                loop {
                    let record = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(Error::Cancelled),
                        record = futures::StreamExt::next(&mut scan) => Ok(record),
                    };
                    let Some(record) = record? else { break };
                    let record = record?;
                    if record.seq < next {
                        Err(Error::Journal("scan returned records out of order".into()))?;
                    }
                    let following = record.seq.checked_add(1);
                    yield record;
                    next = following.ok_or_else(|| Error::Journal("journal sequence exhausted".into()))?;
                }
                // The scan has passed all that was committed before it, also where the newest of it
                // was removed.
                if let Some(observed) = observed {
                    next = next.max(observed.saturating_add(1));
                }
                loop {
                    let committed = head.borrow_and_update().clone();
                    let committed = committed?;
                    if committed.is_some_and(|seq| seq >= next) { break; }
                    let changed = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(Error::Cancelled),
                        changed = head.changed() => changed.map_err(|_| Error::Closed),
                    };
                    changed?;
                }
            }
        })
    }
}

/// Durable, named positions of consumers that follow the journal. A cursor is the next sequence
/// its consumer will process. A consumer commits its own idempotent writes before advancing it.
#[async_trait]
pub trait ConsumerCursors: Send + Sync {
    /// The cursor stored under `name`, or `None` if none was, in which case the consumer starts
    /// at zero. Names are shared across the journal.
    async fn cursor(&self, name: &str) -> Result<Option<u64>, Error>;

    /// Store the larger of the stored cursor and `next_seq`, in one step, and return the value
    /// stored; an equal or smaller `next_seq` leaves the cursor unchanged. Fails for a value past
    /// the committed head plus one (zero for an empty journal). It commits none of the
    /// consumer's own writes and is not a lease: consumers sharing a name coordinate themselves.
    async fn advance_cursor(&self, name: &str, next_seq: u64) -> Result<u64, Error>;
}

/// An agent's history rebuilt from its records as resuming it rebuilds it: the messages of its
/// `MessageAppended` events, in order, where each
/// [`ContextCheckpoint`](crate::event::ContextCheckpoint) replaces the messages before it with its
/// own. Pass one agent's records, as [`Journal::load`] or [`Journal::load_resume`] return them. A
/// resume then answers any tool uses the history ends with, with
/// the results their tools recover ([`Tool::recover`](crate::Tool::recover)) or `unknown outcome`,
/// which this does not add.
///
/// Fails with [`Error::Journal`] for records of more than one agent, or a history a resume would
/// refuse, such as one with a record that needs a [feature](crate::event::UnknownEvent) this build
/// lacks.
pub fn history(records: impl IntoIterator<Item = Record>) -> Result<Vec<Arc<Message>>, Error> {
    let records: Vec<Record> = records.into_iter().collect();
    Ok(replay(&records, None)?.history)
}

/// Whether the agent whose records these are, as [`Journal::load`] or [`Journal::load_resume`]
/// return them, is open: its last `AgentSpawned` or context checkpoint has no `AgentFinished`
/// after it, so its [`last_run`] is [`LastRun::Open`].
pub fn is_open(records: impl IntoIterator<Item = Record>) -> bool {
    matches!(last_run(records), Some(LastRun::Open))
}

/// What an agent's records say of its last run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LastRun {
    /// It has not finished. It is running, or its process stopped or its journal failed first.
    Open,
    /// It was cancelled or shut down before its policy returned a message.
    Stopped(CancelCause),
    /// Its policy returned this message.
    Done(Arc<Message>),
    /// It failed, and nothing had stopped it. Whether a resume would fare better depends on the
    /// kind of the failure and on the program.
    Failed(RunFailure),
}

/// Why an agent's run failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct RunFailure {
    /// The text of its error, as in [`AgentFinished::error`](crate::event::AgentFinished::error).
    pub error: String,
    /// The kind of that error; `None` if the journal does not say it.
    pub kind: Option<ErrorKind>,
}

/// How the last run of the agent whose records these are ended, if it has. Pass the records of one
/// agent, as [`Journal::load`] or [`Journal::load_resume`] return them. `None` if they hold no run.
pub fn last_run(records: impl IntoIterator<Item = Record>) -> Option<LastRun> {
    records.into_iter().fold(None, |last, record| match &*record.event {
        Event::AgentSpawned(_) | Event::ContextCheckpoint(_) => Some(LastRun::Open),
        Event::AgentFinished(finished) => {
            last.map(|_| match (&finished.message, finished.cancel_cause) {
                (Some(message), _) => LastRun::Done(message.clone()),
                (None, Some(cause)) => LastRun::Stopped(cause),
                (None, None) => LastRun::Failed(RunFailure {
                    error: finished.error.clone().unwrap_or_default(),
                    kind: finished.error_kind.clone(),
                }),
            })
        }
        _ => last,
    })
}

/// What the model calls recorded in `records` used, as
/// [`AgentHandle::usage`](crate::AgentHandle::usage) counts them: each journaled
/// [`ModelCallCompleted`](crate::event::ModelCallCompleted) and
/// [`ModelAttemptDiscarded`](crate::event::ModelAttemptDiscarded), and for a reply journaled
/// without one (by [`Session::append_reply`](crate::Session::append_reply), or before model calls
/// were journaled) the usage on its [`MessageAppended`](crate::event::MessageAppended), unless that
/// was [counted](crate::event::MessageAppended::counted) before. Pass records
/// from [`Journal::load`] or [`JournalRead::scan`], of one agent or many, each agent's in sequence
/// order; not [`Journal::load_resume`], which leaves out what came before a context checkpoint.
pub fn usage(records: impl IntoIterator<Item = Record>) -> AgentUsage {
    let mut used = AgentUsage::default();
    // A reply's usage, until the agent's next record shows whether its own completion follows it.
    // A completion without a turn is a sample's.
    let mut replies: HashMap<AgentId, Usage> = HashMap::new();
    for record in records {
        let Some(agent) = record.event.agent() else { continue };
        let reply = replies.remove(&agent);
        let completed = match &*record.event {
            Event::ModelCallCompleted(completed) => Some(completed),
            _ => None,
        };
        let counted = completed.is_some_and(|completed| completed.turn.is_some());
        if let Some(usage) = reply.filter(|_| !counted) {
            used.add_call(usage);
        }
        if let Some(completed) = completed {
            used.add_call(completed.usage);
        }
        if let Event::ModelAttemptDiscarded(attempt) = &*record.event {
            used.add_attempt(attempt.usage, attempt.partial);
        }
        if let Event::MessageAppended(appended) = &*record.event
            && let Some(usage) = appended.usage.filter(|_| !appended.counted)
        {
            replies.insert(agent, usage);
        }
    }
    for usage in replies.into_values() {
        used.add_call(usage);
    }
    used
}

/// Fails if one of `records` needs a feature this build lacks.
pub(crate) fn check_needs(records: &[Record]) -> Result<(), Error> {
    for record in records {
        if let Event::Unknown(unknown) = &*record.event
            && !unknown.needs().is_empty()
        {
            return Err(Error::Journal(format!(
                "record {} needs {:?}, which this build lacks",
                record.seq,
                unknown.needs()
            )));
        }
    }
    Ok(())
}

/// What an agent's records say of it: the entries the kernel resumes it from, and the messages and
/// reply they stand for.
pub(crate) struct Replay {
    pub(crate) ids: Ids,
    pub(crate) entries: Vec<Entry>,
    pub(crate) history: Vec<Arc<Message>>,
    pub(crate) last_reply: Option<LastReply>,
}

/// Read `agent`, or the agent the first record of a history belongs to when `agent` is `None`, from
/// its records. Fails if they break a rule of the history. A restored reply does not measure the
/// history, since nothing records what request produced it.
pub(crate) fn replay(records: &[Record], agent: Option<AgentId>) -> Result<Replay, Error> {
    check_needs(records)?;
    let mut owner = agent;
    let mut ids = Ids::default();
    let mut entries = Vec::with_capacity(records.len());
    let mut history = Vec::new();
    let mut last_reply = None;
    for record in records {
        let entry = match &*record.event {
            Event::AgentSpawned(spawned) => Entry::Spawned { resumed: spawned.resumed },
            Event::AgentFinished(_) => Entry::Finished { cause: None },
            Event::MessageAppended(appended) => {
                let message = appended.message.clone();
                history.push(message.clone());
                if let Some(stop) = appended.stop.clone() {
                    let usage = appended.usage.unwrap_or_default();
                    last_reply = Some(restored_reply(message, stop, usage));
                }
                let message = ids.shape(&appended.message);
                Entry::Message { message, reply: appended.stop.is_some() }
            }
            Event::ContextCheckpoint(checkpoint) => {
                if checkpoint.version != ContextCheckpoint::VERSION {
                    return Err(Error::Journal(format!(
                        "unsupported context checkpoint version {}",
                        checkpoint.version
                    )));
                }
                history = checkpoint.messages.clone();
                last_reply =
                    checkpoint.last_stop.clone().zip(history.last()).map(|(stop, last)| {
                        let usage = checkpoint.last_usage.unwrap_or_default();
                        restored_reply(last.clone(), stop, usage)
                    });
                Entry::Checkpoint(harness_kernel::Checkpoint {
                    messages: ids.shapes(&checkpoint.messages),
                    turns: checkpoint.turn,
                    reply: checkpoint.last_stop.is_some(),
                    interrupted: checkpoint.interrupted,
                })
            }
            Event::AgentInterrupted(interrupted) => Entry::Interrupted { note: interrupted.note },
            Event::ToolCallParked(parked) => Entry::Parked(ids.number(&parked.tool_use)),
            Event::ToolCallUnparked(unparked) => Entry::Unparked(ids.number(&unparked.tool_use)),
            _ => Entry::Record,
        };
        if let Some(agent) = record.event.agent()
            && *owner.get_or_insert(agent) != agent
        {
            return Err(Error::Journal(format!(
                "record {} belongs to agent {agent}, among those of another",
                record.seq
            )));
        }
        entries.push(entry);
    }
    if let Err(invalid) = harness_kernel::replay(&entries) {
        return Err(Error::Journal(format!(
            "record {} breaks a rule of the history: {}",
            records[invalid.at].seq,
            broken(invalid.rule)
        )));
    }
    Ok(Replay { ids, entries, history, last_reply })
}

/// Append `events`, which are durable, to `journal`. Whatever stops it is an [`Error::Journal`],
/// but for an [`Error::HeldElsewhere`] and the error with which the journal refuses the
/// [`AgentSpawned`](Event::AgentSpawned) among them.
pub(crate) async fn append(
    journal: Arc<dyn Journal>,
    events: Vec<Arc<Event>>,
) -> Result<(), Error> {
    let starts = events.iter().any(|event| matches!(**event, Event::AgentSpawned(_)));
    let appended = foreign::run(|| journal.append(&events)).await;
    match appended {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e @ (Error::AlreadyJournaled(_) | Error::StaleResume(_)))) if starts => Err(e),
        Ok(Err(e @ Error::HeldElsewhere(_))) => Err(e),
        Ok(Err(e)) => Err(journal_error(e)),
        Err(panic) => Err(Error::Journal(format!("journal write panicked: {panic}"))),
    }
}

/// `error`, which a journal returned, as an [`Error::Journal`].
pub(crate) fn journal_error(error: Error) -> Error {
    match error {
        Error::Journal(_) => error,
        other => {
            let text = foreign::text(&other);
            foreign::discard(other);
            Error::Journal(text)
        }
    }
}

fn restored_reply(message: Arc<Message>, stop: StopReason, usage: Usage) -> LastReply {
    let outcome = Outcome { counted: true, ..Outcome::new(message, stop, usage) };
    LastReply { outcome, measures_context: false }
}

/// Keeps nothing and loads nothing: a runtime built with it is not durable, and nothing it runs
/// can be resumed. It never refuses a new agent.
pub struct NoopJournal;

#[async_trait]
impl Journal for NoopJournal {
    async fn append(&self, _events: &[Arc<Event>]) -> Result<(), Error> {
        Ok(())
    }
    fn load(&self, _agent: AgentId) -> BoxStream<'static, Result<Record, Error>> {
        Box::pin(futures::stream::empty())
    }
    fn agents(&self) -> BoxStream<'static, Result<AgentId, Error>> {
        Box::pin(futures::stream::empty())
    }
}

/// Milliseconds since the Unix epoch, for [`Record::ts_millis`].
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::event::AgentFinished;
    use crate::event::Custom;
    use crate::event::MessageAppended;

    #[test]
    #[cfg(feature = "preserve_order")]
    fn unregistered_tag_loads_as_unknown_and_saves_back_unchanged() {
        let agent = AgentId::new();
        let event = json!({"event": "gone_event", "agent": agent, "x": {"nested": [1, 2]}});
        let line = json!({"seq": 3, "ts_millis": 1, "event": event}).to_string();
        let record: Record = serde_json::from_str(&line).unwrap();
        let Event::Unknown(unknown) = &*record.event else { panic!("{:?}", record.event) };
        assert_eq!(unknown.tag(), "gone_event");
        assert_eq!(unknown.data()["x"]["nested"], json!([1, 2]));
        assert_eq!(record.event.agent(), Some(agent));
        assert_eq!(serde_json::to_string(&record).unwrap(), line);
        assert_eq!(serde_json::to_string(&record.event).unwrap(), event.to_string());
    }

    #[test]
    fn unknown_without_an_agent_belongs_to_none() {
        let line = json!({"seq": 0, "ts_millis": 1, "event": {"event": "gone_event"}});
        let record: Record = serde_json::from_value(line).unwrap();
        assert_eq!(record.event.agent(), None);

        let line = json!({"seq": 0, "ts_millis": 1, "event": {"event": "gone_event", "agent": 1}});
        assert!(serde_json::from_value::<Record>(line).is_err());
    }

    #[test]
    fn malformed_known_event_is_an_error() {
        let line = json!({
            "seq": 0, "ts_millis": 1,
            "event": {"event": "agent_finished", "agent": "not-a-uuid"},
        });
        let err = serde_json::from_value::<Record>(line).err().unwrap();
        assert!(err.to_string().contains("agent_finished"), "got: {err}");
    }

    #[test]
    fn history_is_one_agents() {
        let appended = |agent| Record {
            seq: 0,
            ts_millis: 0,
            event: Arc::new(Event::from(MessageAppended {
                agent,
                message: Arc::new(Message::user("hi")),
                usage: None,
                stop: None,
                counted: false,
            })),
        };
        let agent = AgentId::new();
        assert_eq!(history([appended(agent), appended(agent)]).unwrap().len(), 2);
        let recorded = |agent| {
            let data = serde_json::Value::Null;
            record(Custom { agent, kind: "note".into(), data, durable: true })
        };
        assert_eq!(history([appended(agent), recorded(agent)]).unwrap().len(), 1);
        let other = AgentId::new();
        for records in [[appended(agent), appended(other)], [appended(agent), recorded(other)]] {
            let err = history(records).unwrap_err();
            assert!(matches!(err, Error::Journal(_)), "got: {err:?}");
        }
    }

    fn record(event: impl Into<Event>) -> Record {
        Record { seq: 0, ts_millis: 0, event: Arc::new(event.into()) }
    }

    fn tokens(input_tokens: u64) -> Usage {
        Usage { input_tokens, output_tokens: 1, ..Usage::default() }
    }

    fn reply(agent: AgentId, usage: Usage) -> Record {
        record(MessageAppended {
            agent,
            message: Arc::new(Message::assistant("ok")),
            usage: Some(usage),
            stop: Some(StopReason::EndTurn),
            counted: false,
        })
    }

    fn completed(agent: AgentId, turn: Option<u32>, usage: Usage) -> Record {
        record(crate::event::ModelCallCompleted {
            agent,
            call: 1,
            turn,
            attempt: None,
            model: None,
            stop: StopReason::EndTurn,
            usage,
        })
    }

    fn prompt(agent: AgentId) -> Record {
        record(MessageAppended {
            agent,
            message: Arc::new(Message::user("go")),
            usage: None,
            stop: None,
            counted: false,
        })
    }

    #[test]
    fn a_reply_and_its_completion_count_once() {
        let agent = AgentId::new();
        let used = usage([
            prompt(agent),
            reply(agent, tokens(10)),
            completed(agent, Some(1), tokens(10)),
            completed(agent, None, tokens(100)),
        ]);
        assert_eq!(used.model_calls, 2);
        assert_eq!(used.tokens, Usage { input_tokens: 110, output_tokens: 2, ..Usage::default() });
    }

    #[test]
    fn a_reply_without_a_completion_counts_its_own_usage() {
        let agent = AgentId::new();
        let used = usage([prompt(agent), reply(agent, tokens(10)), prompt(agent)]);
        assert_eq!((used.model_calls, used.tokens.total()), (1, 11));
        let used = usage([prompt(agent), reply(agent, tokens(10))]);
        assert_eq!(
            (used.model_calls, used.tokens.total()),
            (1, 11),
            "a reply the records end with"
        );
    }

    #[test]
    fn a_reply_without_a_completion_counts_though_a_samples_follows_it() {
        let agent = AgentId::new();
        let used = usage([reply(agent, tokens(10)), completed(agent, None, tokens(100))]);
        assert_eq!((used.model_calls, used.tokens.input_tokens), (2, 110));
    }

    #[test]
    fn a_context_checkpoint_does_not_drop_earlier_usage() {
        let agent = AgentId::new();
        let checkpoint = crate::event::ContextCheckpoint {
            agent,
            version: crate::event::ContextCheckpoint::VERSION,
            lineage: crate::Lineage::root(),
            messages: vec![Arc::new(Message::user("summary"))],
            turn: 1,
            last_stop: None,
            last_usage: Some(tokens(1_000)),
            interrupted: false,
        };
        let used = usage([
            reply(agent, tokens(10)),
            completed(agent, Some(1), tokens(10)),
            record(checkpoint),
            reply(agent, tokens(20)),
            completed(agent, Some(2), tokens(20)),
        ]);
        assert_eq!((used.model_calls, used.tokens.input_tokens), (2, 30));
    }

    #[test]
    fn record_round_trips() {
        let agent = AgentId::new();
        let record = Record {
            seq: 7,
            ts_millis: 9,
            event: Arc::new(Event::from(AgentFinished {
                agent,
                message: None,
                error: Some("boom".into()),
                error_kind: None,
                cancel_cause: None,
            })),
        };
        let back: Record = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        let Event::AgentFinished(finished) = &*back.event else { panic!("{:?}", back.event) };
        assert_eq!(finished.error.as_deref(), Some("boom"));
        assert_eq!((back.seq, back.ts_millis, back.event.agent()), (7, 9, Some(agent)));
    }
}
