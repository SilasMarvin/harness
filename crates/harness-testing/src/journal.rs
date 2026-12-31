use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Record;

/// A [`Journal`] that keeps records in memory, for as long as it lives, and shares the events with
/// whoever appended them. It takes and refuses what a durable journal does. Give it to one
/// [`Harness`](harness_core::Harness) at a time: two that share it can both resume an agent.
#[derive(Default)]
pub struct MemoryJournal {
    records: Mutex<Vec<Record>>,
    /// Number of further `append` calls that succeed; `None` for no limit.
    remaining_appends: Mutex<Option<usize>>,
}

impl MemoryJournal {
    pub fn new() -> Self {
        Self::default()
    }

    /// After `appends` more successful `append` calls, every call fails with [`Error::Journal`]
    /// and stores nothing.
    pub fn fail_after(&self, appends: usize) {
        *self.remaining_appends.lock().unwrap() = Some(appends);
    }

    /// Every record, in sequence order.
    pub fn records(&self) -> Vec<Record> {
        self.records.lock().unwrap().iter().map(clone_record).collect()
    }

    /// The events journaled for `agent`, in order.
    pub fn events_of(&self, agent: AgentId) -> Vec<Arc<Event>> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.event.agent() == Some(agent))
            .map(|r| r.event.clone())
            .collect()
    }
}

#[async_trait]
impl Journal for MemoryJournal {
    /// Fails with [`Error::Journal`], storing nothing, for an event that is not durable, that
    /// belongs to no agent or that [`Event::to_json`] refuses, and with
    /// [`Error::AlreadyJournaled`] for a new agent's `AgentSpawned` when a record it holds, or an
    /// earlier one of `events`, belongs to that agent, and with [`Error::StaleResume`] for a
    /// resume's when the agent's newest record is not the one it was read up to.
    async fn append(&self, events: &[Arc<Event>]) -> harness_core::Result<()> {
        for event in events {
            let refuse = |why: &str| {
                Error::Journal(format!(
                    "MemoryJournal: `{}` {why} and cannot be journaled",
                    event.tag()
                ))
            };
            if event.agent().is_none() {
                return Err(refuse("belongs to no agent"));
            }
            if !event.is_durable() {
                return Err(refuse("is not durable"));
            }
            event.to_json()?;
        }
        let mut records = self.records.lock().unwrap();
        for (i, event) in events.iter().enumerate() {
            let Event::AgentSpawned(spawned) = &**event else { continue };
            let agent = spawned.agent;
            let first = events[..i].iter().all(|earlier| earlier.agent() != Some(agent));
            let newest =
                records.iter().rev().find(|r| r.event.agent() == Some(agent)).map(|r| r.seq);
            if !spawned.resumed && (newest.is_some() || !first) {
                return Err(Error::AlreadyJournaled(agent));
            }
            if spawned.after.is_some() && (spawned.after != newest || !first) {
                return Err(Error::StaleResume(agent));
            }
        }
        if let Some(remaining) = self.remaining_appends.lock().unwrap().as_mut() {
            if *remaining == 0 {
                return Err(Error::Journal("MemoryJournal: injected failure".into()));
            }
            *remaining -= 1;
        }
        let ts_millis = harness_core::now_millis();
        for event in events {
            let seq = records.len() as u64;
            records.push(Record { seq, ts_millis, event: event.clone() });
        }
        Ok(())
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, harness_core::Result<Record>> {
        let records: Vec<_> = self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.event.agent() == Some(agent))
            .map(|r| Ok(clone_record(r)))
            .collect();
        futures::stream::iter(records).boxed()
    }

    fn agents(&self) -> BoxStream<'static, harness_core::Result<AgentId>> {
        let mut agents: Vec<AgentId> = Vec::new();
        for agent in self.records.lock().unwrap().iter().filter_map(|r| r.event.agent()) {
            if !agents.contains(&agent) {
                agents.push(agent);
            }
        }
        futures::stream::iter(agents.into_iter().map(Ok)).boxed()
    }
}

fn clone_record(r: &Record) -> Record {
    Record { seq: r.seq, ts_millis: r.ts_millis, event: r.event.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JournalStore;

    struct Memory(Arc<MemoryJournal>);

    #[async_trait]
    impl JournalStore for Memory {
        type Journal = MemoryJournal;
        async fn open(&self) -> Arc<MemoryJournal> {
            self.0.clone()
        }
        fn shared(&self) -> bool {
            true
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_does_what_a_journal_promises() {
        crate::check_journal(|| Memory(Arc::new(MemoryJournal::new()))).await;
    }

    #[test]
    fn memory_journal_refuses_events_that_are_not_durable_or_belong_to_no_agent() {
        let journal = MemoryJournal::new();
        let agent = AgentId::new();
        let finished = Arc::new(Event::from(harness_core::event::AgentFinished {
            agent,
            message: None,
            error: None,
            error_kind: None,
            cancel_cause: None,
        }));
        let delta = Arc::new(Event::from(harness_core::event::TextDelta {
            agent,
            call: 1,
            text: "hi".into(),
        }));
        let err =
            futures::executor::block_on(journal.append(&[finished.clone(), delta])).unwrap_err();
        assert!(matches!(&err, Error::Journal(m) if m.contains("not durable")), "got: {err:?}");
        let orphan: Event = serde_json::from_value(serde_json::json!({"event": "gone"})).unwrap();
        let err =
            futures::executor::block_on(journal.append(&[finished.clone(), Arc::new(orphan)]))
                .unwrap_err();
        assert!(matches!(&err, Error::Journal(m) if m.contains("no agent")), "got: {err:?}");
        assert!(journal.records().is_empty());
        futures::executor::block_on(journal.append(&[finished])).unwrap();
        assert_eq!(journal.records().len(), 1);
    }
}
