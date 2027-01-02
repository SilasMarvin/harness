//! Does the [`Act`]s of a plan: as a client, or with an agent's `Cx`.

use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::task::RawWaker;
use std::task::RawWakerVTable;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Either;
use harness_core::AgentHandle;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Delivery;
use harness_core::Ended;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::Event;
use harness_core::InboxReservation;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Result;
use harness_core::ToolError;
use harness_core::ToolSet;
use harness_core::event::CustomEvent;
use harness_core::middleware::Middleware;
use harness_core::middleware::Next;
use harness_core::middleware::Spawn;
use harness_core::middleware::SpawnReq;
use harness_core::text_content;
use serde::Deserialize;
use serde::Serialize;

use crate::agent;
use crate::agent::SimTool;
use crate::agent::deep_message;
use crate::agent::race;
use crate::plan::Act;
use crate::plan::Call;
use crate::plan::Micros;
use crate::plan::To;
use crate::rules;
use crate::sched::Sim;
use crate::world::Gone;
use crate::world::Held;
use crate::world::Outcome;
use crate::world::ROOM;
use crate::world::Stopping;
use crate::world::What;
use crate::world::World;

/// A custom event a tool or a policy records.
#[derive(Serialize, Deserialize)]
pub struct Mark {
    pub number: u64,
}

impl CustomEvent for Mark {
    const KIND: &'static str = "sim.mark";
}

/// An event that nests too deep to be kept.
#[derive(Serialize, Deserialize)]
struct TooDeep(serde_json::Value);

impl CustomEvent for TooDeep {
    const KIND: &'static str = "sim.too-deep";
}

/// Someone who acts.
#[derive(Clone)]
pub struct Actor {
    pub world: Arc<World>,
    pub runtime: usize,
    /// `None` for a client.
    pub cx: Option<Cx>,
    /// The run of the agent it has that from: where its policy was seen to start.
    pub run: usize,
    /// The call of a tool or of middleware it acts in.
    pub call: Option<u64>,
    /// It acts on a task of its own.
    pub apart: bool,
}

/// Why an actor stops before its last act.
#[derive(Debug)]
pub enum Halt {
    Failed,
    With(Error),
}

/// Acts that code of core's has done, by a waker or a destructor. They cannot wait, so each is
/// polled once and dropped.
#[derive(Clone)]
struct Callback {
    actor: Actor,
    acts: Vec<Act>,
    /// It panics where another panic unwinds too, which ends the process: core drops this value
    /// beside others, and a panic of one is to be over before it drops the next.
    alone: bool,
}

thread_local! {
    /// How many callbacks run inside each other here.
    static NESTED: Cell<usize> = const { Cell::new(0) };
}

/// One that drops, or wakes, what does the same again goes no deeper than this.
const DEEPEST: usize = 3;

impl Callback {
    fn run(&self) {
        let nested = NESTED.get();
        if nested == DEEPEST {
            return;
        }
        NESTED.set(nested + 1);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.acts()));
        NESTED.set(nested);
        if let Err(panic) = ran {
            std::panic::resume_unwind(panic);
        }
    }

    fn acts(&self) {
        let world = &self.actor.world;
        for act in &self.acts {
            // What a run leaves is dropped after its end.
            if world.sim().ended() || !world.with(|w| w.faulty) {
                return;
            }
            if !matches!(act, Act::Panic) {
                let _ = self.actor.act(act).now_or_never();
            } else if self.alone || !std::thread::panicking() {
                panic!("sim: a callback panicked");
            }
        }
    }
}

/// Does its acts when it is dropped.
pub struct OnDrop(Callback);

impl OnDrop {
    pub fn new(actor: Actor, acts: &[Act]) -> Self {
        Self(Callback { actor, acts: acts.to_vec(), alone: false })
    }

    /// The same, for a value of which core holds several.
    pub fn alone(actor: Actor, acts: &[Act]) -> Self {
        Self(Callback { actor, acts: acts.to_vec(), alone: true })
    }
}

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.run();
    }
}

impl std::fmt::Debug for OnDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnDrop")
    }
}

/// An error that does something when it is dropped.
#[derive(Debug)]
struct Holding(#[expect(dead_code, reason = "held for its drop")] OnDrop);

impl std::fmt::Display for Holding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sim: an error that holds something")
    }
}

impl std::error::Error for Holding {}

/// Behind a waker that does something when it is woken, and each time a clone of it is dropped:
/// one that acted only with its last clone would show nothing of a drop while another is held.
struct Hostile {
    woken: Callback,
    dropped: Callback,
}

impl Hostile {
    /// Runs `f` with the waker, of which this is no clone.
    fn with<T>(self: Arc<Self>, f: impl FnOnce(&Waker) -> T) -> T {
        let data = Arc::as_ptr(&self).cast();
        // SAFETY: `HOSTILE` upholds the `RawWaker` contract for a pointer to an `Arc`'s value, of
        // which each clone owns a count. This one owns none, is never dropped, and `self` outlives
        // it.
        let waker = ManuallyDrop::new(unsafe { Waker::from_raw(RawWaker::new(data, &HOSTILE)) });
        f(&waker)
    }
}

static HOSTILE: RawWakerVTable =
    RawWakerVTable::new(clone_hostile, wake_hostile, wake_hostile_by_ref, drop_hostile);

unsafe fn clone_hostile(data: *const ()) -> RawWaker {
    // SAFETY: `data` points to the value of an `Arc` that is alive.
    unsafe { Arc::increment_strong_count(data.cast::<Hostile>()) };
    RawWaker::new(data, &HOSTILE)
}

unsafe fn wake_hostile(data: *const ()) {
    // SAFETY: as in `drop_hostile`.
    let hostile = unsafe { Arc::from_raw(data.cast::<Hostile>()) };
    hostile.woken.run();
}

unsafe fn wake_hostile_by_ref(data: *const ()) {
    // SAFETY: `data` points to the value of an `Arc` that is alive.
    let hostile = unsafe { &*data.cast::<Hostile>() };
    hostile.woken.run();
}

unsafe fn drop_hostile(data: *const ()) {
    // SAFETY: `data` points to the value of an `Arc`, of which this call owns a count.
    let hostile = unsafe { Arc::from_raw(data.cast::<Hostile>()) };
    hostile.dropped.run();
}

/// A task that whoever wakes it polls on the spot.
struct Inline {
    sim: Sim,
    /// Taken while it is polled.
    acting: Mutex<Option<BoxFuture<'static, ()>>>,
}

impl Wake for Inline {
    fn wake(self: Arc<Self>) {
        let Some(mut acting) = self.acting.lock().unwrap().take() else { return };
        let waker = Waker::from(self.clone());
        let mut cx = std::task::Context::from_waker(&waker);
        let polled =
            std::panic::AssertUnwindSafe(|| self.sim.hostile(|| acting.poll_unpin(&mut cx)));
        if let Ok(Poll::Pending) = std::panic::catch_unwind(polled) {
            *self.acting.lock().unwrap() = Some(acting);
        }
    }
}

/// Which inbox a spawned agent gets.
#[derive(Clone, Copy)]
enum Inbox {
    Fresh,
    /// One reserved just before, and sent something.
    Reserved,
    /// See [`Act::Spawn`].
    Slot(usize),
}

/// Notes on drop that whoever waited for something stopped waiting.
struct Waiting<'a> {
    world: &'a World,
    dropped: Option<What>,
    /// Declared before what is dropped after this.
    gone: Option<&'a Gone<'a>>,
}

impl Waiting<'_> {
    fn ended(mut self, what: What) {
        self.dropped = None;
        self.world.saw(what);
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(what) = self.dropped.take() {
            match self.gone {
                Some(gone) => gone.begins(what),
                None => _ = self.world.saw(what),
            }
        }
    }
}

/// Sees what `Cx::call_agent` does to start its sub-agent, and makes that an agent of the plan.
struct Starts {
    actor: Actor,
    id: AgentId,
    entry: usize,
    prompt: String,
}

#[async_trait]
impl Middleware<Spawn> for Starts {
    async fn handle(&self, mut input: SpawnReq, next: Next<Spawn>) -> Result<AgentHandle> {
        let Actor { world, runtime, run, call, .. } = &self.actor;
        let (runtime, run, call, lifetime) = (*runtime, *run, *call, input.lifetime());
        let parent = input.lineage().parent();
        let held: Vec<_> = world.with(|w| {
            let held = w.records.iter().filter(|record| record.event.agent() == Some(self.id));
            held.map(|record| matches!(&*record.event, Event::AgentFinished(_))).collect()
        });
        // One whose start failed to be written may have a finish only.
        let fresh = held.iter().all(|finish| *finish);
        let (label, entry) = match held.is_empty() {
            true => match world.new_agent(self.entry) {
                Some(label) => (label, self.entry),
                None => return Err(Error::Failed("sim: no more agents".into())),
            },
            false => {
                let label = world.name(self.id);
                let Some(entry) = self.actor.entry(self.id) else {
                    return Err(Error::Failed("sim: an agent of no entry".into()));
                };
                (label, entry)
            }
        };
        let version = world.plan.agents[entry].instructions;
        let start = if held.is_empty() {
            let prompt = Arc::new(Message::user(self.prompt.clone()));
            let seed = version.map(agent::instructions).into_iter().chain([prompt]).collect();
            let (label, into) = (label.clone(), None);
            world.saw(What::Spawning { runtime, label, parent, run, lifetime, call, seed, into })
        } else {
            let (agent, prompt) = (self.id, fresh.then(|| self.prompt.clone()));
            let instructions = version.map(|version| agent::instructions(version).text());
            let resuming = What::Resuming {
                runtime,
                agent,
                instructions,
                prompt,
                parent,
                run,
                lifetime,
                call,
            };
            let start = world.saw(resuming);
            world.saw(What::CallAgentResumed { start });
            start
        };
        let ended = |result: Outcome<()>| match (held.is_empty(), result) {
            (false, result) => What::Resumed { resume: start, result },
            (true, Outcome::Ok(())) => What::Spawned { spawn: start, result: Outcome::Ok(self.id) },
            (true, Outcome::Err(e)) => What::Spawned { spawn: start, result: Outcome::Err(e) },
            (true, Outcome::Dropped) => What::Spawned { spawn: start, result: Outcome::Dropped },
        };
        input.agent = agent::agent(world, runtime, entry, &label, start, version);
        let waiting = Waiting { world, dropped: Some(ended(Outcome::Dropped)), gone: None };
        let started = next.run(input).await;
        match &started {
            Ok(handle) => {
                waiting.ended(ended(Outcome::Ok(())));
                world.with(|w| w.handles.push(Held { start, handle: handle.clone() }));
                self.actor.reach(runtime, self.id);
            }
            Err(error) => waiting.ended(ended(Outcome::Err(error.clone()))),
        }
        started
    }
}

impl Actor {
    pub fn client(world: Arc<World>, runtime: usize) -> Self {
        Self { world, runtime, cx: None, run: 0, call: None, apart: false }
    }

    pub fn holding(world: Arc<World>, runtime: usize, cx: Cx) -> Self {
        let run = world.run_of(cx.agent_id());
        Self { world, runtime, cx: Some(cx), run, call: None, apart: false }
    }

    pub async fn all(&self, acts: &[Act]) -> Result<(), Halt> {
        for act in acts {
            self.act(act).await?;
        }
        Ok(())
    }

    pub fn act<'a>(&'a self, act: &'a Act) -> BoxFuture<'a, Result<(), Halt>> {
        async move {
            if !self.world.may_act() {
                return Ok(());
            }
            match act {
                Act::Wait(micros) => self.world.wait(*micros).await,
                Act::Record | Act::Emit => {
                    let Some(cx) = &self.cx else { return Ok(()) };
                    let (agent, number) = (cx.agent_id(), self.world.number());
                    let (runtime, mark) = (self.runtime, Mark { number });
                    if matches!(act, Act::Emit) {
                        let error = cx.emit(&mark).err();
                        self.world.saw(What::Emitted { runtime, agent, number, error });
                        return Ok(());
                    }
                    let mut recording = std::pin::pin!(cx.record(&mark));
                    let recorded = match futures::poll!(&mut recording) {
                        Poll::Ready(recorded) => recorded,
                        Poll::Pending => {
                            self.world.saw(What::Recording { agent, number });
                            recording.await
                        }
                    };
                    self.world.refused("record", &recorded);
                    let ok = recorded.is_ok();
                    self.world.saw(What::Recorded { runtime, agent, number, ok });
                }
                Act::RecordTooDeep => {
                    let Some(cx) = &self.cx else { return Ok(()) };
                    let agent = cx.agent_id();
                    let error = cx.emit(&TooDeep(rules::too_deep())).err();
                    self.world.saw(What::TookTooDeep { agent, content: false, error });
                    let error = cx.record(&TooDeep(rules::too_deep())).await.err();
                    self.world.saw(What::TookTooDeep { agent, content: false, error });
                }
                Act::Sleep(micros) => {
                    let Some(cx) = &self.cx else { return Ok(()) };
                    let sleep = self.world.number();
                    self.world.saw(What::Sleeping { sleep, micros: *micros });
                    let dropped = Some(What::Slept { sleep, over: false });
                    let waiting = Waiting { world: &self.world, dropped, gone: None };
                    cx.sleep(Duration::from_micros(*micros)).await;
                    waiting.ended(What::Slept { sleep, over: true });
                }
                Act::AwaitDelivery(patience) => {
                    let Some(cx) = &self.cx else { return Ok(()) };
                    let own = self.call.is_none();
                    let waited = await_delivery(&self.world, cx, self.run, own);
                    race(waited, self.world.sim().wait(*patience)).await;
                }
                Act::Park { acts, give_up } => self.park(acts, *give_up).await,
                Act::Send(to) => self.send(*to),
                Act::SendTooDeep(to) => {
                    let Some(to) = self.agent(*to) else { return Ok(()) };
                    let (agent, endpoint) = (self.id(), self.endpoint());
                    let deep = || deep_message().content;
                    let requested = match &self.cx {
                        Some(cx) => cx.request(to, deep(), Duration::ZERO).await,
                        None => endpoint.request(to, deep(), Duration::ZERO).await,
                    };
                    let sent = match &self.cx {
                        Some(cx) => cx.send(to, deep()),
                        None => endpoint.send(to, deep()),
                    };
                    for error in [requested.err(), sent.err()] {
                        self.world.saw(What::TookTooDeep { agent, content: true, error });
                    }
                }
                Act::Request { to, wait } => self.request(*to, *wait).await,
                Act::Interrupt { to, note } => {
                    if let Some(id) = self.agent(*to) {
                        self.world.interrupt(self.runtime, id, *note, None);
                    }
                }
                Act::InterruptDelivery { to, back, note, of } => {
                    let Some(id) = self.agent(*to) else { return Ok(()) };
                    let Some(of) = self.agent(of.unwrap_or(*to)) else { return Ok(()) };
                    let accepted = self.world.with(|w| {
                        let accepted = w.accepted.get(&of)?;
                        accepted.len().checked_sub(back + 1).map(|at| accepted[at].0)
                    });
                    if let Some(delivery) = accepted {
                        self.world.interrupt(self.runtime, id, *note, Some(delivery));
                    }
                }
                Act::Cancel(to) => {
                    if let Some(id) = self.agent(*to) {
                        self.world.cancel(self.runtime, id);
                    }
                }
                Act::CloseInbox(to) => {
                    if let Some(id) = self.agent(*to) {
                        let endpoint = self.endpoint();
                        let close = || endpoint.close_inbox(id);
                        self.world.stop(self.runtime, Stopping::CloseInbox(id), close);
                    }
                }
                Act::Spawn { agent, lifetime, give_up, join, reserve, into, elsewhere } => {
                    let runtime = if *elsewhere && self.cx.is_none() { 1 } else { self.runtime };
                    let by = Actor { runtime, ..self.clone() };
                    let inbox = match into {
                        Some(slot) => Inbox::Slot(*slot),
                        None if *reserve => Inbox::Reserved,
                        None => Inbox::Fresh,
                    };
                    let spawned = by.spawn(*agent, *lifetime, *give_up, inbox).await;
                    if let (Some(id), Some(wait)) = (spawned, join) {
                        self.join(id, *wait).await;
                    }
                }
                Act::Reserve(slot) => {
                    if let Some(harness) = self.world.harness(self.runtime) {
                        self.slot(*slot, || harness.reserve_inbox());
                    }
                }
                Act::Look(agent) => {
                    if let Some(cx) = &self.cx {
                        let _ = cx.turn();
                    }
                    if let Some(Held { start, handle }) = self.held(To::Agent(*agent)) {
                        let since = self.world.so_far();
                        let (snapshot, usage) = (handle.snapshot(), handle.usage());
                        self.world.saw(What::Looked {
                            agent: handle.id(),
                            start,
                            since,
                            model_calls: usage.model_calls,
                            history: snapshot.history.clone(),
                            turn: snapshot.turn,
                        });
                    }
                }
                Act::Unreserve(slot) => {
                    let slot = self.world.with(|w| w.slots.remove(slot));
                    drop(slot);
                }
                Act::Join { agent, wait } => {
                    if let Some(id) = self.agent(To::Agent(*agent)) {
                        self.join(id, *wait).await;
                    }
                }
                Act::Invoke(acts) => {
                    let Some(cx) = &self.cx else { return Ok(()) };
                    let entry = self.entry(cx.agent_id());
                    let plan = entry.and_then(|entry| self.world.plan.agents.get(entry));
                    let tool = SimTool::new(self.world.clone(), self.runtime, "act");
                    let must_finish = plan.is_some_and(|plan| plan.must_finish.invoked);
                    let tool = Arc::new(tool.apart(self.apart).must_finish(must_finish));
                    let tools = Arc::new(ToolSet::new(vec![tool]).expect("one tool"));
                    let call = Call { acts: acts.clone(), ..Call::default() };
                    let input = serde_json::to_value(call).expect("a call is JSON");
                    let invoked = cx.invoke_tool(tools, "act", input);
                    if let Some(result) = self.world.until(None, invoked).await {
                        let (agent, run) = (cx.agent_id(), self.run);
                        let stopped = matches!(result, Err(ToolError::Cancelled(_)));
                        let result = result.map(|v| v.to_string()).map_err(|e| e.to_string());
                        self.world.saw(What::Invoked { agent, run, stopped, result });
                    }
                }
                Act::HoldToken => self.hold_token(),
                Act::AwaitToken(patience) => {
                    let Some(cx) = &self.cx else { return Ok(()) };
                    let token = cx.cancel_token();
                    race(token.cancelled(), self.world.sim().wait(*patience)).await;
                    // One given out once the first is cancelled is so too.
                    if let Some(call) = self.call.filter(|_| token.is_cancelled()) {
                        let cancelled = cx.cancel_token().is_cancelled();
                        self.world.saw(What::Token { agent: cx.agent_id(), call, cancelled });
                    }
                }
                Act::Background(acts) => {
                    let (actor, acts) = (Actor { apart: true, ..self.clone() }, acts.clone());
                    let caught = async move {
                        let acts = std::panic::AssertUnwindSafe(actor.all(&acts));
                        let _ = acts.catch_unwind().await;
                    };
                    self.world.sim().spawn_task(caught);
                }
                Act::Inline(acts) => {
                    let (actor, acts) = (Actor { apart: true, ..self.clone() }, acts.clone());
                    let acting = async move { _ = actor.all(&acts).await };
                    let sim = self.world.sim();
                    Arc::new(Inline { sim, acting: Mutex::new(Some(acting.boxed())) }).wake();
                }
                Act::Fail => return Err(Halt::Failed),
                Act::Panic if self.cx.is_some() => panic!("sim: an act panicked"),
                Act::Panic => {}
                Act::Resume { agent, give_up, instructions, prompt, elsewhere, under, join } => {
                    let found = self.agent(To::Agent(*agent));
                    let started = match (&self.cx, under, found) {
                        (None, _, Some(id)) => {
                            let runtime = if *elsewhere { 1 } else { self.runtime };
                            let by = Actor { runtime, ..self.clone() };
                            let lifetime = Lifetime::Detached;
                            by.resume(id, lifetime, *give_up, *instructions, *prompt).await;
                            found
                        }
                        (Some(_), Some(lifetime), Some(id)) => {
                            self.resume(id, *lifetime, *give_up, *instructions, *prompt).await;
                            found
                        }
                        (Some(_), Some(lifetime), None) => {
                            self.spawn(*agent, *lifetime, *give_up, Inbox::Fresh).await
                        }
                        (None, _, None) | (Some(_), None, _) => None,
                    };
                    if let (Some(id), Some(wait)) = (started, join) {
                        self.join(id, *wait).await;
                    }
                }
                Act::CallAgent { agent, key, give_up } => {
                    self.call_agent(*agent, *key, *give_up).await;
                }
                Act::Abandon { agent } => {
                    if let (None, Some(id)) = (&self.cx, self.agent(To::Agent(*agent))) {
                        self.abandon(id).await;
                    }
                }
                Act::Shutdown if self.cx.is_none() => {
                    let world = self.world.clone();
                    self.world.until(None, world.shutdown(self.runtime, 0)).await;
                }
                Act::ShutdownWithGrace { grace, give_up } if self.cx.is_none() => {
                    let world = self.world.clone();
                    self.world.until(*give_up, world.shutdown(self.runtime, *grace)).await;
                }
                Act::DropHarness if self.cx.is_none() => {
                    drop(self.world.with(|w| w.runtimes[self.runtime].harness.take()));
                }
                Act::DropHarnessOutside if self.cx.is_none() => {
                    let harness = self.world.with(|w| w.runtimes[self.runtime].harness.take());
                    if let Some(harness) = harness {
                        harness.outside.store(true, Ordering::SeqCst);
                    }
                }
                Act::Shutdown
                | Act::ShutdownWithGrace { .. }
                | Act::DropHarness
                | Act::DropHarnessOutside => {}
                Act::Together { each, give_up } => {
                    let each = each.iter().map(|acts| self.all(acts));
                    self.world.until(*give_up, futures::future::join_all(each)).await;
                }
                Act::Neglect { act, after, then } => {
                    let begun = self.world.so_far();
                    let patience = self.world.sim().wait(*after);
                    match futures::future::select(self.act(act), patience).await {
                        Either::Left((done, _)) => {
                            done?;
                            self.all(then).await?;
                        }
                        Either::Right(((), held)) => {
                            let unpolled = self.world.saw(What::Unpolled { begun });
                            self.all(then).await?;
                            self.world.saw(What::Polled { unpolled });
                            held.await?;
                        }
                    }
                }
                Act::Guarded { acts, dropped } => {
                    let _guard = OnDrop::new(self.clone(), dropped);
                    self.all(acts).await?;
                }
                Act::Hostile { act, woken, dropped, after } => {
                    let woken = Callback { actor: self.clone(), acts: woken.clone(), alone: false };
                    let dropped =
                        Callback { actor: self.clone(), acts: dropped.clone(), alone: false };
                    let hostile = Arc::new(Hostile { woken, dropped });
                    let begun = self.world.so_far();
                    let mut acting = self.act(act);
                    let sim = self.world.sim();
                    let polled = sim.hostile(|| {
                        hostile.with(|waker| {
                            acting.poll_unpin(&mut std::task::Context::from_waker(waker))
                        })
                    });
                    if let Poll::Ready(done) = polled {
                        return done;
                    }
                    let unpolled = self.world.saw(What::Unpolled { begun });
                    self.world.wait(*after).await;
                    self.world.saw(What::Polled { unpolled });
                    acting.await?;
                }
                Act::FailHolding(acts) => {
                    let holding = Holding(OnDrop::new(self.clone(), acts));
                    return Err(Halt::With(std::io::Error::other(holding).into()));
                }
                Act::FailAs(ending) => {
                    return Err(Halt::With(ending.error()));
                }
                Act::Listen(patience) => {
                    let Some(harness) = self.world.harness(self.runtime) else { return Ok(()) };
                    let mut events = harness.subscribe(ROOM);
                    drop(harness);
                    let listened = async { while events.recv().await.is_ok() {} };
                    race(listened, self.world.sim().wait(*patience)).await;
                }
                Act::OnFinish { agent, wait, acts } => {
                    let Some(harness) = self.world.harness(self.runtime) else { return Ok(()) };
                    let mut events = harness.subscribe(ROOM);
                    drop(harness);
                    let finish = async {
                        while let Ok(event) = events.recv().await {
                            if let Event::AgentFinished(finished) = &*event
                                && self.agent(To::Agent(*agent)) == Some(finished.agent)
                            {
                                return Some(event);
                            }
                        }
                        None
                    };
                    let finish = race(finish, self.world.sim().wait(*wait)).await.flatten();
                    if let Some(event) = finish {
                        self.world.saw(What::Noticed { event });
                        self.act(&Act::Look(*agent)).await?;
                        self.all(acts).await?;
                    }
                }
                Act::TestAgent(acts) => {
                    let harness = self.world.harness(self.runtime);
                    let Some(harness) = harness.filter(|_| self.cx.is_none()) else {
                        return Ok(());
                    };
                    let cx = Cx::for_test(&harness);
                    drop(harness);
                    let agent = cx.agent_id();
                    self.world.with(|w| {
                        let name = format!("test{}", w.number());
                        w.names.insert(agent, name)
                    });
                    let keeps = |act: &Act| {
                        matches!(act, Act::Background(_) | Act::Inline(_) | Act::Hostile { .. })
                    };
                    let last = !acts.iter().any(|act| act.any(&keeps));
                    let gone = Gone::new(&self.world);
                    let actor = Actor::holding(self.world.clone(), self.runtime, cx);
                    // Dropped before the actor, whether or not its acts panic.
                    let _dropped = Waiting {
                        world: &self.world,
                        dropped: Some(What::TestAgentDropped { agent, last }),
                        gone: Some(&gone),
                    };
                    let _ = actor.all(acts).await;
                }
            }
            Ok(())
        }
        .boxed()
    }

    fn endpoint(&self) -> Arc<Endpoint> {
        self.world.with(|w| w.runtimes[self.runtime].endpoint.clone())
    }

    /// The agent, or for `To::Clients` the endpoint, that `to` names from here.
    fn agent(&self, to: To) -> Option<AgentId> {
        match to {
            To::Agent(agent) => self.world.with(|w| w.latest.get(agent).copied().flatten()),
            To::Parent => self.cx.as_ref().and_then(|cx| cx.lineage().parent()),
            To::Me => self.cx.as_ref().map(Cx::agent_id),
            To::Clients => Some(self.endpoint().id()),
            To::Slot(slot) => self.world.with(|w| w.slots.get(&slot).map(|inbox| inbox.id())),
        }
    }

    /// The id it sends as.
    fn id(&self) -> AgentId {
        self.cx.as_ref().map_or_else(|| self.endpoint().id(), Cx::agent_id)
    }

    fn token(&self) -> String {
        format!("m{}", self.world.number())
    }

    fn send(&self, to: To) {
        if let Some(to) = self.agent(to) {
            self.send_to(to);
        }
    }

    fn send_to(&self, to: AgentId) {
        let (runtime, token) = (self.runtime, self.token());
        let (content, endpoint) = (text_content(token.clone()), self.endpoint());
        self.world.saw(What::Sending { runtime, token: token.clone(), to, from: self.id() });
        let sent = match &self.cx {
            Some(cx) => cx.send(to, content),
            None => self.world.sim().hot(|| endpoint.send(to, content)),
        };
        self.world.refused("send", &sent);
        let id = sent.ok();
        if let Some(id) = id {
            self.world.with(|w| w.accepted.entry(to).or_default().push((id, token.clone())));
        }
        self.world.saw(What::Sent { token, id });
    }

    /// Does `acts` with the call it acts in parked.
    async fn park(&self, acts: &[Act], give_up: Option<Micros>) {
        let Some(cx) = &self.cx else { return };
        let (world, park) = (&self.world, self.world.number());
        world.saw(What::Parking { agent: cx.agent_id(), call: self.call, park });
        let dropped = What::ParkEnded { park, result: Outcome::Dropped };
        let waiting = Waiting { world, dropped: Some(dropped), gone: None };
        let guarded = async {
            world.saw(What::ParkBegun { park });
            // What it does then makes no difference to the park.
            let _ = self.all(acts).await;
            world.saw(What::ParkOver { park });
        };
        let Some(result) = world.until(give_up, cx.parked(guarded)).await else { return };
        let result = match result {
            Ok(()) => Outcome::Ok(()),
            Err(error) => Outcome::Err(error),
        };
        waiting.ended(What::ParkEnded { park, result });
    }

    async fn request(&self, to: To, wait: Option<Micros>) {
        let Some(to) = self.agent(to) else { return };
        let token = self.token();
        let (content, endpoint) = (text_content(token.clone()), self.endpoint());
        let timeout = wait.map_or(Duration::MAX, Duration::from_micros);
        let blocks = self.cx.is_some() && !self.apart;
        let (runtime, from) = (self.runtime, self.id());
        let requesting = What::Requesting { runtime, token: token.clone(), to, from, wait, blocks };
        self.world.saw(requesting);
        let dropped = What::Answered { token: token.clone(), result: Outcome::Dropped };
        let waiting = Waiting { world: &self.world, dropped: Some(dropped), gone: None };
        let request = async {
            match &self.cx {
                Some(cx) => cx.request(to, content, timeout).await,
                None => endpoint.request(to, content, timeout).await,
            }
        };
        let Some(answer) = self.world.until(None, request).await else { return };
        let result = match answer {
            Ok(reply) => Outcome::Ok(reply.text()),
            Err(error) => Outcome::Err(error),
        };
        waiting.ended(What::Answered { token, result });
    }

    async fn spawn(
        &self,
        entry: usize,
        lifetime: Lifetime,
        give_up: Option<Micros>,
        inbox: Inbox,
    ) -> Option<AgentId> {
        let world = &self.world;
        let harness = world.harness(self.runtime);
        if self.cx.is_none() && harness.is_none() {
            return None;
        }
        let label = world.new_agent(entry)?;
        let plan = &world.plan.agents[entry];
        let parent = self.cx.as_ref().map(Cx::agent_id);
        let lifetime = if self.cx.is_some() { lifetime } else { Lifetime::Detached };
        let messages = agent::seed(world, plan.seed);
        let instructions = plan.instructions.map(agent::instructions);
        let seed = instructions.into_iter().chain(messages.clone()).collect();
        let reserved = || match (&self.cx, &harness) {
            (Some(cx), _) => cx.reserve_inbox(),
            (None, Some(harness)) => harness.reserve_inbox(),
            (None, None) => unreachable!("a client spawns through a harness"),
        };
        let slot = match inbox {
            Inbox::Slot(slot) => Some(self.slot(slot, reserved)),
            Inbox::Reserved | Inbox::Fresh => None,
        };
        let spawning = What::Spawning {
            runtime: self.runtime,
            label: label.clone(),
            parent,
            run: self.run,
            lifetime,
            call: self.call,
            seed,
            into: slot.as_ref().map(|inbox| inbox.id()),
        };
        let spawn = world.saw(spawning);
        let agent = agent::agent(world, self.runtime, entry, &label, spawn, plan.instructions);
        let dropped = What::Spawned { spawn, result: Outcome::Dropped };
        let waiting = Waiting { world, dropped: Some(dropped), gone: None };
        let execute = async {
            let reservation = match inbox {
                Inbox::Reserved => Some(reserved()),
                Inbox::Slot(_) | Inbox::Fresh => None,
            };
            let mut builder = match (&self.cx, &harness) {
                (Some(cx), _) => cx.spawn(agent, lifetime),
                (None, Some(harness)) => harness.spawn(agent),
                (None, None) => unreachable!("a client spawns through a harness"),
            };
            builder = builder.seed(messages);
            if let Some(reservation) = &reservation {
                self.send_to(reservation.id());
                builder = builder.inbox(reservation);
            }
            if let Some(slot) = &slot {
                builder = builder.inbox(slot);
            }
            builder.execute().await
        };
        let handle = match world.until(give_up, execute).await? {
            Ok(handle) => handle,
            Err(error) => {
                waiting.ended(What::Spawned { spawn, result: Outcome::Err(error) });
                return None;
            }
        };
        let id = handle.id();
        waiting.ended(What::Spawned { spawn, result: Outcome::Ok(id) });
        world.with(|w| w.handles.push(Held { start: spawn, handle }));
        self.reach(self.runtime, id);
        Some(id)
    }

    /// What is reserved under the number `slot`, made by `reserve` if nothing is.
    fn slot(
        &self,
        slot: usize,
        reserve: impl FnOnce() -> InboxReservation,
    ) -> Arc<InboxReservation> {
        if let Some(inbox) = self.world.with(|w| w.slots.get(&slot).cloned()) {
            return inbox;
        }
        let inbox = Arc::new(reserve());
        self.world.with(|w| w.names.insert(inbox.id(), format!("slot{slot}")));
        self.world.saw(What::Reserved { runtime: self.runtime, inbox: inbox.id() });
        // From here on others may use it.
        let other = self.world.with(|w| w.slots.insert(slot, inbox.clone()));
        drop(other);
        inbox
    }

    async fn resume(
        &self,
        id: AgentId,
        lifetime: Lifetime,
        give_up: Option<Micros>,
        instructions: Option<u8>,
        prompt: bool,
    ) {
        let (world, runtime) = (&self.world, self.runtime);
        let harness = world.harness(runtime);
        let Some(entry) = self.entry(id) else { return };
        if self.cx.is_none() && harness.is_none() {
            return;
        }
        let label = world.name(id);
        let version = instructions.or(world.plan.agents[entry].instructions);
        let instructions = version.map(|version| agent::instructions(version).text());
        let prompt = prompt.then(|| format!("prompt {}", world.number()));
        let resuming = What::Resuming {
            runtime,
            agent: id,
            instructions,
            prompt: prompt.clone(),
            parent: self.cx.as_ref().map(Cx::agent_id),
            run: self.run,
            lifetime,
            call: self.call,
        };
        let resume = world.saw(resuming);
        let agent = agent::agent(world, runtime, entry, &label, resume, version);
        let dropped = What::Resumed { resume, result: Outcome::Dropped };
        let waiting = Waiting { world, dropped: Some(dropped), gone: None };
        let mut builder = match (&self.cx, &harness) {
            (Some(cx), _) => cx.resume(id, agent, lifetime),
            (None, Some(harness)) => harness.resume(id, agent),
            (None, None) => unreachable!("a client resumes through a harness"),
        };
        if let Some(prompt) = prompt {
            builder = builder.prompt(prompt);
        }
        let result = match world.until(give_up, builder.execute()).await {
            None => return,
            Some(Ok(handle)) => {
                world.with(|w| w.handles.push(Held { start: resume, handle }));
                Outcome::Ok(())
            }
            Some(Err(error)) => Outcome::Err(error),
        };
        let resumed = matches!(result, Outcome::Ok(()));
        waiting.ended(What::Resumed { resume, result });
        if resumed {
            self.reach(runtime, id);
        }
    }

    async fn call_agent(&self, entry: usize, key: u8, give_up: Option<Micros>) {
        let Some(cx) = &self.cx else { return };
        let (world, named) = (&self.world, key.to_string());
        let prompt = format!("prompt {}", world.number());
        let id = cx.call_agent(&named, agent::nobody(Vec::new())).id();
        let (agent, call) = (cx.agent_id(), self.call);
        let run = world.saw(What::CallAgent { runtime: self.runtime, agent, call, key, id });
        let starts = Starts { actor: self.clone(), id, entry, prompt: prompt.clone() };
        let sub_agent = cx.call_agent(&named, agent::nobody(vec![Arc::new(starts)])).prompt(prompt);
        let dropped = What::CallAgentEnded { run, result: Outcome::Dropped };
        let waiting = Waiting { world, dropped: Some(dropped), gone: None };
        let Some(result) = world.until(give_up, sub_agent.run_unparked()).await else { return };
        let result = match result {
            Ok(Ended { result: Ok(message), .. }) => Outcome::Ok(Ok(message.text())),
            Ok(Ended { result: Err(failure), .. }) => Outcome::Ok(Err(failure.error)),
            Err(error) => Outcome::Err(error),
        };
        waiting.ended(What::CallAgentEnded { run, result });
    }

    /// Notes whether the agent `id`, just started, can be reached: whether its inbox and its
    /// controls are registered.
    fn reach(&self, runtime: usize, id: AgentId) {
        let Some(harness) = self.world.harness(runtime) else { return };
        let reached = crate::sched::quiet(|| harness.live_agents().iter().any(|a| a.id == id));
        self.world.saw(What::Reachable { agent: id, reached });
    }

    fn entry(&self, id: AgentId) -> Option<usize> {
        self.world.with(|w| w.latest.iter().position(|latest| *latest == Some(id))).or_else(|| {
            let name = self.world.name(id);
            name.strip_prefix('a')?.split('.').next()?.parse().ok()
        })
    }

    /// Resumes or abandons every agent that the journal says has work left, as the plan's recovery
    /// says.
    pub async fn recover(&self) {
        let recovery = self.world.plan.recovery;
        for id in self.world.with(|w| w.agents_with_work_left()) {
            if recovery.abandon {
                self.abandon(id).await;
            } else if !recovery.roots || self.world.with(|w| w.is_root(id)) {
                let (instructions, prompt) = (recovery.instructions, recovery.prompt);
                self.resume(id, Lifetime::Detached, None, instructions, prompt).await;
            }
        }
    }

    async fn abandon(&self, id: AgentId) {
        let Some(harness) = self.world.harness(self.runtime) else { return };
        let runtime = self.runtime;
        let abandon = self.world.saw(What::Abandoning { runtime, agent: id });
        let result = match self.world.until(None, harness.abandon(id)).await {
            None => Outcome::Dropped,
            Some(Ok(_)) => Outcome::Ok(()),
            Some(Err(error)) => Outcome::Err(error),
        };
        self.world.saw(What::Abandoned { abandon, agent: id, result });
    }

    /// The latest handle of the agent `to` names.
    fn held(&self, to: To) -> Option<Held> {
        let id = self.agent(to)?;
        self.world.with(|w| w.handles.iter().rev().find(|held| held.handle.id() == id).cloned())
    }

    async fn join(&self, id: AgentId, wait: Micros) {
        let handle = self
            .world
            .with(|w| w.handles.iter().rev().find(|held| held.handle.id() == id).cloned());
        let Some(Held { start, handle }) = handle else { return };
        match self.world.until(Some(wait), handle.join()).await {
            Some(result) => {
                self.world.saw(What::Joined { agent: id, start, result });
            }
            None => self.world.note(|| format!("join of {} given up", self.world.name(id))),
        }
    }

    /// Hands the call's token to a task that looks at it once the call has ended.
    fn hold_token(&self) {
        let (Some(cx), Some(call)) = (&self.cx, self.call) else { return };
        let (world, agent, token) = (self.world.clone(), cx.agent_id(), cx.cancel_token());
        let ended = world.call_ended(call);
        self.world.sim().spawn_task(async move {
            ended.await;
            world.wait(10).await;
            let cancelled = token.is_cancelled();
            world.saw(What::Token { agent, call, cancelled });
        });
    }
}

/// Waits for a delivery to the agent of `cx`, which is its policy's `own` or that of a call.
pub async fn await_delivery(
    world: &World,
    cx: &Cx,
    run: usize,
    own: bool,
) -> harness_core::Result<()> {
    let (agent, wait) = (cx.agent_id(), world.number());
    world.saw(What::Awaiting { agent, run, own, wait });
    let dropped = What::Awaited { agent, run, wait, result: Outcome::Dropped };
    let gone = Gone::new(world);
    let waited = std::pin::pin!(cx.wait_for_delivery());
    let waiting = Waiting { world, dropped: Some(dropped), gone: Some(&gone) };
    let waited = waited.await;
    let result = match &waited {
        Ok(()) => Outcome::Ok(()),
        Err(error) => Outcome::Err(error.clone()),
    };
    waiting.ended(What::Awaited { agent, run, wait, result });
    waited
}

/// Notes that `agent` received `delivery`, which was still queued at `since`.
pub fn took(world: &World, agent: AgentId, delivery: &Delivery, since: Option<usize>) {
    world.saw(What::Took {
        agent,
        token: delivery.text(),
        from: delivery.from(),
        request: delivery.is_request(),
        withdrawn: delivery.is_withdrawn(),
        id: delivery.id(),
        since,
    });
}

/// A delivery that was received. That it is dropped is noted if it is a request nobody answered.
pub struct Taken {
    world: Arc<World>,
    /// There until it is given away.
    delivery: Option<Delivery>,
    answered: bool,
}

impl Taken {
    pub fn new(world: Arc<World>, delivery: Delivery) -> Self {
        Self { world, delivery: Some(delivery), answered: false }
    }

    pub fn get(&self) -> &Delivery {
        self.delivery.as_ref().expect("it is still here")
    }

    /// Whether `reply` answers it.
    pub fn answer(&mut self, reply: impl FnOnce(&Delivery) -> Result<()>) -> bool {
        self.answered = true;
        let replied = reply(self.get());
        self.world.refused("reply", &replied);
        replied.is_ok()
    }

    pub fn give(mut self) -> Delivery {
        self.delivery.take().expect("it is still here")
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if let Some(delivery) = self.delivery.take_if(|d| d.is_request() && !self.answered) {
            self.world.saw(What::LetGo { token: delivery.text() });
        }
    }
}

/// Answers the requests that come to `endpoint` until its inbox closes: some at once, some after
/// a time a request may also give up after, and some never.
pub async fn answer_requests(world: Arc<World>, runtime: usize, endpoint: Arc<Endpoint>) {
    loop {
        let delivery = match endpoint.recv().await {
            Ok(delivery) => delivery,
            Err(Error::Closed) => {
                world.saw(What::EndpointClosed { runtime });
                return;
            }
            Err(error) => {
                world.note(|| format!("the clients' endpoint failed: {error}"));
                return;
            }
        };
        let token = delivery.text();
        took(&world, endpoint.id(), &delivery, None);
        let mut delivery = Taken::new(world.clone(), delivery);
        if !delivery.get().is_request() {
            continue;
        }
        let wait = match crate::rng::hash_str(&token) % 5 {
            0 => 0,
            1 | 2 => 10,
            3 => 50,
            _ => continue,
        };
        let (world, endpoint) = (world.clone(), endpoint.clone());
        world.clone().sim().spawn_task(async move {
            world.wait(wait).await;
            let answer = text_content(format!("re {token}"));
            let sim = world.sim();
            let ok = delivery.answer(|delivery| sim.hot(|| endpoint.reply(delivery, answer)));
            world.saw(What::Replied { token, ok });
        });
    }
}
