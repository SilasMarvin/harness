//! The simulated journal. It keeps every promise `Journal` makes and none it does not: an append
//! that fails may have kept its events.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Journal;
use harness_core::Record;
use harness_core::Result;

use crate::act::OnDrop;
use crate::plan::Fault;
use crate::plan::Io;
use crate::plan::Kept;
use crate::world::State;
use crate::world::Stored;
use crate::world::What;
use crate::world::World;

pub struct SimJournal {
    pub world: Arc<World>,
    pub runtime: usize,
    pub _dropped: OnDrop,
}

pub fn failed(what: &str) -> Error {
    Error::Journal(format!("sim: {what}"))
}

/// Why the journal must refuse `events`, given its records: they start an agent it has records of,
/// or resume one from a record that is not its newest.
fn refusal(w: &State, events: &[Arc<Event>]) -> Option<Error> {
    events.iter().find_map(|event| {
        let Event::AgentSpawned(spawned) = &**event else { return None };
        let newest = || w.records.iter().rfind(|r| r.event.agent() == Some(spawned.agent));
        match spawned.after {
            _ if !spawned.resumed => newest().map(|_| Error::AlreadyJournaled(spawned.agent)),
            Some(after) if newest().is_none_or(|newest| newest.seq != after) => {
                Some(Error::StaleResume(spawned.agent))
            }
            _ => None,
        }
    })
}

#[async_trait]
impl Journal for SimJournal {
    async fn append(&self, events: &[Arc<Event>]) -> Result<()> {
        let (world, runtime) = (&self.world, self.runtime);
        let agent = events[0].agent().expect("a journaled event belongs to an agent");
        let append = world.with(|w| w.begin_append(runtime, events));
        let fault = world.start(Io::Append, runtime, &world.name(agent), Some(agent)).await;
        if world.plan.append_takes > 0 {
            world.wait(world.plan.append_takes).await;
        }
        let fault = match fault {
            Some(Fault::Down) => {
                world.with(|w| w.take_down(runtime));
                fault
            }
            _ if world.with(|w| w.is_down(runtime)) => Some(Fault::Down),
            _ => fault,
        };
        let keep = match fault {
            Some(
                Fault::Fail(Kept::None) | Fault::Crash(Kept::None) | Fault::Down | Fault::Panic,
            ) => 0,
            _ => events.len(),
        };
        let refused = world.with(|w| {
            let refused = refusal(w, events);
            w.keep(append, if refused.is_some() { &[] } else { &events[..keep] });
            refused
        });
        if let Some(refused) = refused {
            world.saw(What::Appended { append, ok: false });
            return Err(refused);
        }
        match fault {
            Some(Fault::Fail(_) | Fault::Down) => {
                world.saw(What::Appended { append, ok: false });
                return Err(failed("the append failed"));
            }
            Some(Fault::Panic) => {
                world.saw(What::Appended { append, ok: false });
                panic!("sim: the journal panicked");
            }
            Some(Fault::Crash(_)) => {
                world.crash();
                return std::future::pending().await;
            }
            _ => {}
        }
        world.end(fault, runtime, Some(agent)).await;
        world.saw(What::Appended { append, ok: true });
        Ok(())
    }

    fn load(&self, agent: AgentId) -> BoxStream<'static, Result<Record>> {
        let (world, runtime) = (self.world.clone(), self.runtime);
        let read = async move {
            let fault = world.start(Io::Load, runtime, &world.name(agent), Some(agent)).await;
            let records = match fault {
                Some(Fault::Fail(_)) => vec![Err(failed("the load failed"))],
                _ => world.with(|w| {
                    let of = w.records.iter().filter(|r| r.event.agent() == Some(agent));
                    of.map(|r| Ok(record(r))).collect()
                }),
            };
            world.end(fault, runtime, Some(agent)).await;
            futures::stream::iter(records)
        };
        futures::stream::once(read).flatten().boxed()
    }

    fn agents(&self) -> BoxStream<'static, Result<AgentId>> {
        let agents = self.world.with(|w| w.agents());
        futures::stream::iter(agents.into_iter().map(Ok)).boxed()
    }
}

pub fn record(stored: &Stored) -> Record {
    Record { seq: stored.seq, ts_millis: stored.at / 1_000, event: stored.event.clone() }
}
