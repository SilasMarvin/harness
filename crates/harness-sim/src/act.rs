//! Does the [`Act`]s of a plan: as a client, or with an agent's `Cx`.

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use harness_core::AgentId;
use harness_core::Cx;
use harness_core::Endpoint;
use harness_core::Error;
use harness_core::InboxReservation;
use harness_core::Lifetime;
use harness_core::Result;
use harness_core::ToolSet;
use harness_core::event::CustomEvent;
use harness_core::text_content;
use serde::Deserialize;
use serde::Serialize;

use crate::agent;
use crate::agent::SimTool;
use crate::plan::Act;
use crate::plan::Call;
use crate::plan::Micros;
use crate::plan::To;
use crate::world::Outcome;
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

/// Someone who acts.
#[derive(Clone)]
pub struct Actor {
    pub world: Arc<World>,
    pub runtime: usize,
    /// `None` for a client.
    pub cx: Option<Cx>,
    /// The call of a tool or of middleware it acts in.
    pub call: Option<u64>,
}

/// Why an actor stops before its last act.
#[derive(Debug)]
pub enum Halt {
    Failed,
}

/// Notes on drop that whoever waited for something stopped waiting.
struct Waiting<'a> {
    world: &'a World,
    dropped: Option<What>,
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
            self.world.saw(what);
        }
    }
}

impl Actor {
    pub fn client(world: Arc<World>, runtime: usize) -> Self {
        Self { world, runtime, cx: None, call: None }
    }

    pub fn holding(world: Arc<World>, runtime: usize, cx: Cx) -> Self {
        Self { world, runtime, cx: Some(cx), call: None }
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
                    let mark = Mark { number: self.world.number() };
                    if matches!(act, Act::Emit) {
                        let _ = cx.emit(&mark);
                        return Ok(());
                    }
                    let ok = cx.record(&mark).await.is_ok();
                    self.world.saw(What::Recorded { agent: cx.agent_id(), ok });
                }
                Act::Send(to) => self.send(*to),
                Act::Request { to, wait } => self.request(*to, *wait).await,
                Act::Interrupt { to, note } => {
                    if let Some(id) = self.agent(*to) {
                        self.world.interrupt(self.runtime, id, *note);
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
                        let close = || endpoint.close_inbox(id).is_ok();
                        self.world.stop(self.runtime, Stopping::CloseInbox(id), close);
                    }
                }
                Act::Spawn { agent, lifetime, give_up, join, reserve } => {
                    let spawned = self.spawn(*agent, *lifetime, *give_up, *reserve).await;
                    if let (Some(id), Some(wait)) = (spawned, join) {
                        self.join(id, *wait).await;
                    }
                }
                Act::Join { agent, wait } => {
                    if let Some(id) = self.agent(To::Agent(*agent)) {
                        self.join(id, *wait).await;
                    }
                }
                Act::Invoke(acts) => {
                    let Some(cx) = &self.cx else { return Ok(()) };
                    let tool = Arc::new(SimTool::new(self.world.clone(), self.runtime, "act"));
                    let tools = Arc::new(ToolSet::new(vec![tool]).expect("one tool"));
                    let call = Call { acts: acts.clone(), ..Call::default() };
                    let input = serde_json::to_value(call).expect("a call is JSON");
                    let _ = self.world.until(None, cx.invoke_tool(tools, "act", input)).await;
                }
                Act::HoldToken => self.hold_token(),
                Act::Background(acts) => {
                    let (actor, acts) = (self.clone(), acts.clone());
                    let caught = async move {
                        let acts = std::panic::AssertUnwindSafe(actor.all(&acts));
                        let _ = acts.catch_unwind().await;
                    };
                    self.world.sim().spawn_task(caught);
                }
                Act::Fail => return Err(Halt::Failed),
                Act::Panic if self.cx.is_some() => panic!("sim: an act panicked"),
                Act::Panic => {}
                Act::Resume { agent, give_up, instructions, prompt, elsewhere } => {
                    if let (None, Some(id)) = (&self.cx, self.agent(To::Agent(*agent))) {
                        let runtime = if *elsewhere { 1 } else { self.runtime };
                        self.resume(runtime, id, *give_up, *instructions, *prompt).await;
                    }
                }
                Act::Abandon { agent } => {
                    if let (None, Some(id)) = (&self.cx, self.agent(To::Agent(*agent))) {
                        self.abandon(id).await;
                    }
                }
                Act::Shutdown if self.cx.is_none() => {
                    let world = self.world.clone();
                    self.world.until(None, world.shutdown(self.runtime)).await;
                }
                Act::DropHarness if self.cx.is_none() => {
                    drop(self.world.with(|w| w.runtimes[self.runtime].harness.take()));
                }
                Act::Shutdown | Act::DropHarness => {}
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
        }
    }

    fn token(&self) -> String {
        format!("m{}", self.world.number())
    }

    fn send(&self, to: To) {
        let Some(to) = self.agent(to) else { return };
        let token = self.token();
        let (content, endpoint) = (text_content(token.clone()), self.endpoint());
        let (sent, from) = match &self.cx {
            Some(cx) => (cx.send(to, content), cx.agent_id()),
            None => (self.world.sim().hot(|| endpoint.send(to, content)), endpoint.id()),
        };
        if sent.is_ok() {
            self.world.saw(What::Sent { token, to, from });
        }
    }

    async fn request(&self, to: To, wait: Option<Micros>) {
        let Some(to) = self.agent(to) else { return };
        let token = self.token();
        let (content, endpoint) = (text_content(token.clone()), self.endpoint());
        let timeout = wait.map_or(Duration::MAX, Duration::from_micros);
        self.world.saw(What::Requesting { token: token.clone(), to });
        let dropped = What::Answered { token: token.clone(), result: Outcome::Dropped };
        let waiting = Waiting { world: &self.world, dropped: Some(dropped) };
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
        reserve: bool,
    ) -> Option<AgentId> {
        let world = &self.world;
        let harness = world.harness(self.runtime);
        if self.cx.is_none() && harness.is_none() {
            return None;
        }
        let label = world.new_agent(entry)?;
        let plan = &world.plan.agents[entry];
        let agent = agent::agent(world, self.runtime, entry, &label, plan.instructions);
        let parent = self.cx.as_ref().map(Cx::agent_id);
        let lifetime = if self.cx.is_some() { lifetime } else { Lifetime::Detached };
        let spawn = world.saw(What::Spawning { label, parent, lifetime, call: self.call });
        let dropped = What::Spawned { spawn, result: Outcome::Dropped };
        let waiting = Waiting { world, dropped: Some(dropped) };
        let execute = async {
            let reservation: Option<InboxReservation> =
                reserve.then(|| match (&self.cx, &harness) {
                    (Some(cx), _) => cx.reserve_inbox(),
                    (None, Some(harness)) => harness.reserve_inbox(),
                    (None, None) => unreachable!("a client spawns through a harness"),
                });
            let mut builder = match (&self.cx, &harness) {
                (Some(cx), _) => cx.spawn(agent, lifetime),
                (None, Some(harness)) => harness.spawn(agent),
                (None, None) => unreachable!("a client spawns through a harness"),
            };
            builder = builder.seed(agent::seed(world, plan.seed));
            if let Some(reservation) = &reservation {
                builder = builder.inbox(reservation);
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
        world.with(|w| w.handles.push((self.runtime, handle)));
        self.reach(self.runtime, id);
        Some(id)
    }

    async fn resume(
        &self,
        runtime: usize,
        id: AgentId,
        give_up: Option<Micros>,
        instructions: Option<u8>,
        prompt: bool,
    ) {
        let world = &self.world;
        let (Some(harness), Some(entry)) = (world.harness(runtime), self.entry(id)) else { return };
        let label = world.name(id);
        let instructions = instructions.or(world.plan.agents[entry].instructions);
        let agent = agent::agent(world, runtime, entry, &label, instructions);
        let resume = world.saw(What::Resuming { runtime, agent: id });
        let dropped = What::Resumed { resume, result: Outcome::Dropped };
        let waiting = Waiting { world, dropped: Some(dropped) };
        let mut builder = harness.resume(id, agent);
        if prompt {
            builder = builder.prompt(format!("prompt {}", world.number()));
        }
        let result = match world.until(give_up, builder.execute()).await {
            None => return,
            Some(Ok(handle)) => {
                world.with(|w| w.handles.push((runtime, handle)));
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

    /// Resumes or abandons every agent the journal holds open, as the plan's recovery says.
    pub async fn recover(&self) {
        let recovery = self.world.plan.recovery;
        for id in self.world.with(|w| w.open_agents()) {
            if recovery.abandon {
                self.abandon(id).await;
            } else {
                self.resume(self.runtime, id, None, recovery.instructions, recovery.prompt).await;
            }
        }
    }

    async fn abandon(&self, id: AgentId) {
        let Some(harness) = self.world.harness(self.runtime) else { return };
        let result = match self.world.until(None, harness.abandon(id)).await {
            None => Outcome::Dropped,
            Some(Ok(_)) => Outcome::Ok(()),
            Some(Err(error)) => Outcome::Err(error),
        };
        self.world.saw(What::Abandoned { agent: id, result });
    }

    async fn join(&self, id: AgentId, wait: Micros) {
        let handle = self.world.with(|w| {
            w.handles.iter().rev().find(|(_, handle)| handle.id() == id).map(|(_, h)| h.clone())
        });
        let Some(handle) = handle else { return };
        let joined = self.world.until(Some(wait), handle.join()).await;
        let name = self.world.name(id);
        self.world.note(|| match joined {
            None => format!("join of {name} given up"),
            Some(Ok(_)) => format!("joined {name}"),
            Some(Err(error)) => format!("joined {name}: {error}"),
        });
    }

    /// Hands the call's token to a task that looks at it once the call has ended.
    fn hold_token(&self) {
        let (Some(cx), Some(call)) = (&self.cx, self.call) else { return };
        let (world, agent, token) = (self.world.clone(), cx.agent_id(), cx.cancel_token());
        let ended = move |what: &What| match what {
            What::ToolEnded { call: c, .. } | What::LayerEnded { call: c, .. } => *c == call,
            _ => false,
        };
        self.world.sim().spawn_task(async move {
            while !world.with(|w| w.seen.iter().any(|seen| ended(&seen.what))) {
                world.wait(10).await;
            }
            world.wait(10).await;
            let cancelled = token.is_cancelled();
            world.saw(What::Token { agent, call, cancelled });
        });
    }
}

/// Answers the requests that come to `endpoint` until its inbox closes: some at once, some after
/// a time a request may also give up after, and some never.
pub async fn answer_requests(world: Arc<World>, endpoint: Arc<Endpoint>) {
    loop {
        let delivery = match endpoint.recv().await {
            Ok(delivery) => delivery,
            Err(Error::Closed) => return,
            Err(error) => {
                world.note(|| format!("the clients' endpoint failed: {error}"));
                return;
            }
        };
        if !delivery.is_request() {
            continue;
        }
        let token = delivery.text();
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
            let ok = world.sim().hot(|| endpoint.reply(&delivery, answer)).is_ok();
            world.saw(What::Replied { token, ok });
        });
    }
}
