//! Runs a plan: its workload, the process starting again after each crash, and at the end a
//! resume of every agent, to see that the journal it left is good.

use std::num::NonZeroUsize;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use futures::StreamExt;
use futures::channel::oneshot;
use futures::stream::BoxStream;
use harness_core::Agent;
use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Harness;
use harness_core::Message;
use harness_core::ModelRequest;
use harness_core::Policy;
use harness_core::Provider;
use harness_core::ProviderEvent;
use harness_core::Result;
use harness_core::Session;

use crate::act;
use crate::act::Actor;
use crate::agent::race;
use crate::check;
use crate::check::Violation;
use crate::journal::SimJournal;
use crate::plan::Act;
use crate::plan::Micros;
use crate::plan::Plan;
use crate::policy::live;
use crate::rng::hash;
use crate::sched::End;
use crate::sched::Schedule;
use crate::sched::Sim;
use crate::sched::quiet;
use crate::world::Live;
use crate::world::Owned;
use crate::world::Runtime;
use crate::world::What;
use crate::world::World;

/// How often the process may start.
const MOST_STARTS: usize = 4;
/// How long clients are waited for before the runtime shuts down.
const PATIENCE: Micros = 60_000;

/// What a run left.
pub struct Run {
    pub world: Arc<World>,
    pub violations: Vec<Violation>,
    /// Scheduling points passed in the first start.
    pub points: u64,
}

/// A resume, at the end of a run, of an agent its journal holds.
pub struct Probe {
    pub agent: AgentId,
    /// The instructions it was resumed with, if they changed.
    pub instructions: Option<&'static str>,
    pub result: Result<Live>,
}

pub fn run(plan: &Plan) -> Run {
    let world = World::new(plan.clone());
    let mut ends = Vec::new();
    let mut panics = Vec::new();
    let mut points = 0;
    let mut now = 0;
    for phase in 0..MOST_STARTS {
        let seed = hash(&[plan.schedule.seed, phase as u64]);
        let at = if phase == 0 { plan.schedule.at.clone() } else { Vec::new() };
        let sim = Sim::new(Schedule { seed, at, ..plan.schedule.clone() }, now);
        world.begin(sim.clone(), phase);
        world.with(|w| w.faulty = phase + 1 < MOST_STARTS);
        let end = sim.run(process(world.clone(), phase));
        if phase == 0 {
            points = sim.points();
        }
        now = sim.now() + 1_000;
        panics.extend(sim.panics());
        leave(&world);
        ends.push(end.clone());
        if end != End::Crashed {
            break;
        }
        world.with(|w| w.reload());
    }
    let probes = match ends.last() {
        Some(End::Done | End::Crashed) => probe(&world, now),
        _ => Vec::new(),
    };
    let violations = world.with(|w| check::all(plan, w, &ends, &panics, &probes));
    Run { world, violations, points }
}

/// Lets go of the process's runtimes, which hold the world.
fn leave(world: &World) {
    let left = world.with(|w| (std::mem::take(&mut w.runtimes), std::mem::take(&mut w.handles)));
    drop(left);
}

/// Starts `runtimes` runtimes that share the journal.
fn start(world: &Arc<World>, runtimes: usize) {
    for runtime in 0..runtimes {
        let journal = SimJournal { world: world.clone(), runtime };
        let harness = Harness::builder(Arc::new(journal)).executor(Arc::new(world.sim())).build();
        let endpoint = Arc::new(harness.endpoint());
        let events = harness.subscribe(NonZeroUsize::new(100_000).expect("not 0"));
        let harness = Some(Owned::new(harness, world.clone(), runtime));
        world.with(|w| {
            w.names.insert(endpoint.id(), "clients".into());
            w.runtimes.push(Runtime::new(harness, endpoint.clone()));
        });
        world.sim().spawn_task(act::answer_requests(world.clone(), endpoint));
        world.sim().spawn_task(receive(world.clone(), runtime, events));
    }
}

/// One life of the process.
async fn process(world: Arc<World>, phase: usize) {
    world.saw(What::Phase(match phase {
        0 => "the process starts".into(),
        _ => "the process starts again".into(),
    }));
    let elsewhere = |act: &Act| matches!(act, Act::Resume { elsewhere: true, .. });
    let runtimes = 1 + usize::from(world.plan.clients.iter().flatten().any(elsewhere));
    start(&world, runtimes);
    let sim = world.sim();
    let clients = if phase == 0 { world.plan.clients.len() } else { 1 };
    let mut done = Vec::new();
    for client in 0..clients {
        let (tx, rx) = oneshot::channel::<()>();
        let world = world.clone();
        done.push(rx);
        sim.spawn_task(async move {
            let actor = Actor::client(world.clone(), 0);
            if phase == 0 {
                let _ = actor.all(&world.plan.clients[client]).await;
            } else {
                actor.recover().await;
            }
            drop(tx);
        });
    }
    let done = futures::future::join_all(done).shared();
    race(done.clone(), sim.wait(PATIENCE)).await;
    let grace = hash(&[world.plan.schedule.seed, 77, phase as u64]) % 4;
    world.wait([0, 10, 200, 20_000][grace as usize]).await;
    for runtime in 0..runtimes {
        world.shutdown(runtime).await;
        if world.harness(runtime).is_none() {
            // Dropping it does not wait for its agents.
            sim.wait(PATIENCE).await;
        }
    }
    done.await;
    sim.settled().await;
    for runtime in 0..runtimes {
        let harness = world.harness(runtime);
        let live = harness.map_or(0, |h| quiet(|| h.live_agents().len()));
        world.saw(What::Quiet { runtime, unfinished: sim.unfinished(), live });
    }
    let handles = world.with(|w| w.handles.clone());
    for (_, handle) in handles {
        let usage = quiet(|| handle.usage());
        let (model_calls, input_tokens) = (usage.model_calls, usage.tokens.input_tokens);
        world.saw(What::Used { agent: handle.id(), model_calls, input_tokens });
    }
}

/// Notes the durable events a subscription yields.
async fn receive(world: Arc<World>, runtime: usize, mut events: harness_core::Events) {
    while let Ok(event) = quiet_next(&mut events).await {
        if let Event::AgentSpawned(spawned) = &*event {
            let (world, agent) = (world.clone(), spawned.agent);
            world.clone().sim().spawn_task(async move {
                world.wait(10).await;
                let ending = |w: &mut crate::world::State| check::is_ending(w, agent, runtime);
                let harness = world.harness(runtime);
                if let Some(harness) = harness
                    && !world.with(ending)
                {
                    let listed = quiet(|| harness.live_agents().iter().any(|a| a.id == agent));
                    world.saw(What::Listed { agent, listed });
                }
            });
        }
        if event.is_durable() {
            world.saw(What::Received { runtime, event });
        }
    }
    world.saw(What::SubscriptionEnded { runtime });
}

/// The next event, received with no scheduling point: the subscription holds a lock meanwhile that
/// every task which emits takes.
async fn quiet_next(events: &mut harness_core::Events) -> Result<Arc<Event>> {
    std::future::poll_fn(|cx| quiet(|| events.poll_next_unpin(cx))).await.ok_or(Error::Closed)
}

const PROBES: [Option<&str>; 3] = [None, Some("probe one"), Some("probe two")];

/// Resumes every agent the journal holds, with nothing going wrong, as it is and then with other
/// instructions, twice. The journal is left as it was.
fn probe(world: &Arc<World>, now: Micros) -> Vec<Probe> {
    let (records, seen, agents) = world.with(|w| {
        w.reload();
        (w.records.clone(), w.seen.len(), w.agents())
    });
    let sim = Sim::new(Schedule::fifo(), now);
    world.begin(sim.clone(), MOST_STARTS);
    world.with(|w| w.faulty = false);
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    let (probed, held) = (world.clone(), agents.clone());
    sim.run(async move {
        start(&probed, 1);
        let harness = probed.harness(0).expect("just started");
        for agent in held {
            for instructions in PROBES {
                let result = probe_one(&harness, agent, instructions).await;
                let _ = tx.unbounded_send(Probe { agent, instructions, result });
            }
        }
        drop(harness);
        probed.shutdown(0).await;
    });
    leave(world);
    world.with(|w| {
        w.records = records;
        w.seen.truncate(seen);
    });
    let mut probes = Vec::new();
    while let Ok(probe) = rx.try_recv() {
        probes.push(probe);
    }
    probes
}

async fn probe_one(
    harness: &Harness,
    id: AgentId,
    instructions: Option<&'static str>,
) -> Result<Live> {
    let (tx, rx) = oneshot::channel();
    let look = Look(std::sync::Mutex::new(Some(tx)));
    let mut agent = Agent::new(Arc::new(NoModel), Arc::new(look));
    if let Some(instructions) = instructions {
        agent = agent.instructions(instructions);
    }
    let handle = harness.resume(id, agent).execute().await?;
    let _ = handle.join().await;
    rx.await.map_err(|_| Error::Failed("the resumed policy did not run".into()))
}

/// A policy that hands over what its session holds and ends.
struct Look(std::sync::Mutex<Option<oneshot::Sender<Live>>>);

#[async_trait]
impl Policy for Look {
    fn name(&self) -> std::borrow::Cow<'static, str> {
        "Look".into()
    }

    async fn run(&self, session: &mut Session) -> Result<Arc<Message>> {
        if let Some(tx) = self.0.lock().expect("never poisoned").take() {
            let _ = tx.send(live(session));
        }
        Ok(Arc::new(Message::assistant("looked")))
    }
}

struct NoModel;

impl Provider for NoModel {
    fn model(&self) -> &str {
        "none"
    }

    fn complete(&self, _request: ModelRequest) -> BoxStream<'static, ProviderEvent> {
        futures::stream::empty().boxed()
    }
}
