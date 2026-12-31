//! Runs a plan: its workload, the process starting again after each crash, and at the end a
//! resume of every agent, to see that the journal it left is good.

use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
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
use harness_core::event::ToolCallOrigin;

use crate::act;
use crate::act::Actor;
use crate::act::OnDrop;
use crate::agent::Counting;
use crate::agent::race;
use crate::check;
use crate::check::Violation;
use crate::journal::SimJournal;
use crate::plan::Micros;
use crate::plan::Plan;
use crate::policy::live;
use crate::rng::hash;
use crate::sched::End;
use crate::sched::Schedule;
use crate::sched::Sim;
use crate::sched::quiet;
use crate::world::Held;
use crate::world::Live;
use crate::world::Owned;
use crate::world::ROOM;
use crate::world::Runtime;
use crate::world::SMALL;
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
        leave(&world, &end);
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
    // A panic from here on is a bug of the checks, and says where.
    let _ = std::panic::take_hook();
    let violations = world.with(|w| check::all(plan, w, &ends, &panics, &probes));
    Run { world, violations, points }
}

/// Lets go of the process's runtimes, which hold the world. A lock of theirs may be held for good
/// after a deadlock.
fn leave(world: &World, end: &End) {
    let left = world.with(|w| {
        let slots = std::mem::take(&mut w.slots);
        (std::mem::take(&mut w.runtimes), std::mem::take(&mut w.handles), slots)
    });
    match end {
        End::Deadlock { .. } => std::mem::forget(left),
        _ => drop(left),
    }
}

/// Starts `runtimes` runtimes that share the journal.
fn start(world: &Arc<World>, runtimes: usize) {
    for runtime in 0..runtimes {
        let dropped =
            OnDrop::new(Actor::client(world.clone(), runtime), &world.plan.journal_dropped);
        let journal = Arc::new(SimJournal { world: world.clone(), runtime, _dropped: dropped });
        let held = Arc::downgrade(&journal);
        let harness = Harness::builder(journal)
            .executor(Arc::new(world.sim()))
            .layer_spawn(Arc::new(Counting { world: world.clone(), runtime }))
            .build();
        let endpoint = Arc::new(harness.endpoint());
        let events = harness.subscribe(ROOM);
        let small = harness.subscribe(NonZeroUsize::new(SMALL).expect("not 0"));
        let harness = Owned::new(harness, world.clone(), runtime);
        world.with(|w| {
            w.names.insert(endpoint.id(), "clients".into());
            w.runtimes.push(Runtime::new(harness, endpoint.clone(), held));
        });
        world.sim().spawn_task(act::answer_requests(world.clone(), runtime, endpoint));
        world.sim().spawn_task(receive(world.clone(), runtime, events, small));
    }
}

/// One life of the process.
async fn process(world: Arc<World>, phase: usize) {
    world.saw(What::Phase(match phase {
        0 => "the process starts".into(),
        _ => "the process starts again".into(),
    }));
    let runtimes = 1 + usize::from(world.plan.has_second_runtime());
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
                for act in &world.plan.clients[client] {
                    // A waker or a destructor of the simulator's own may panic in it.
                    let _ = AssertUnwindSafe(actor.act(act)).catch_unwind().await;
                }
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
        world.shutdown(runtime, 0).await;
        if world.harness(runtime).is_none() {
            // Dropping it does not wait for its agents.
            sim.wait(PATIENCE).await;
            world.shutdown_used(runtime).await;
        }
    }
    done.await;
    sim.settled().await;
    for runtime in 0..runtimes {
        let harness = world.harness(runtime);
        // A test agent is listed for as long as something holds its `Cx`.
        let held = |agent: &AgentId| world.name(*agent).starts_with("test");
        let live = harness.map_or_else(Vec::new, |h| quiet(|| h.live_agents()));
        let live = live.iter().filter(|live| !held(&live.id)).count();
        let journal = world.with(|w| w.runtimes[runtime].journal.strong_count() > 0);
        world.saw(What::Quiet { runtime, unfinished: sim.unfinished(), live, journal });
    }
    let handles = world.with(|w| w.handles.clone());
    for Held { start, handle } in handles {
        let agent = handle.id();
        world.saw(match quiet(|| handle.join().now_or_never()) {
            Some(result) => What::Joined { agent, start, result },
            None => What::Unjoined { agent },
        });
        let (usage, tree) = quiet(|| (handle.usage(), handle.usage_with_descendants()));
        let snapshot = quiet(|| handle.snapshot());
        world.saw(What::Used {
            agent,
            start,
            model_calls: usage.model_calls,
            input_tokens: usage.tokens.input_tokens,
            with_descendants: tree.model_calls,
            history: snapshot.history.clone(),
            turn: snapshot.turn,
        });
    }
}

/// Notes the events a subscription yields, and then those that are left in a `small` one, which
/// nothing has read before.
async fn receive(
    world: Arc<World>,
    runtime: usize,
    mut events: harness_core::Events,
    mut small: harness_core::Events,
) {
    while let Ok(event) = quiet_next(&mut events).await {
        world.saw(match event.is_durable() {
            true => What::Received { runtime, event },
            false => What::Telemetry { runtime, event },
        });
    }
    let left = |events: &mut harness_core::Events| -> Vec<Arc<Event>> {
        std::iter::from_fn(|| quiet(|| events.try_recv()).ok().flatten()).collect()
    };
    world.saw(What::Lagging { runtime, events: left(&mut small) });
    let cancelled = world.with(|w| std::mem::take(&mut w.runtimes[runtime].cancelled));
    for (stop, agent, mut events) in cancelled {
        // Those of this run of it.
        let events = left(&mut events).into_iter().take_while(
            |event| !matches!(&**event, Event::AgentSpawned(spawned) if spawned.agent == agent),
        );
        let tool_uses: Vec<String> = events
            .filter_map(|event| match &*event {
                Event::ToolCallStarted(started)
                    if started.agent == agent && started.origin == ToolCallOrigin::Model =>
                {
                    Some(started.tool_use.clone())
                }
                _ => None,
            })
            .collect();
        if !tool_uses.is_empty() {
            world.saw(What::StartedAfter { stop, agent, tool_uses });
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
    let end = sim.run(async move {
        start(&probed, 1);
        let harness = probed.harness(0).expect("just started");
        for agent in held {
            for instructions in PROBES {
                let result = probe_one(&harness, agent, instructions).await;
                let _ = tx.unbounded_send(Probe { agent, instructions, result });
            }
        }
        drop(harness);
        probed.shutdown(0, 0).await;
    });
    leave(world, &end);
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
