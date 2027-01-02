//! Spawn and resume builders.
//!
//! `Harness::spawn(agent)` and `Cx::spawn(agent, lifetime)` both return a [`SpawnBuilder`], which
//! collects the seed (a prompt or messages) and an optional inbox, then spawns at `execute()`
//! time. The two differ in the lineage and scope they give the new agent.
//! `Harness::resume(id, agent)` and `Cx::resume(id, agent, lifetime)` return a [`ResumeBuilder`],
//! which continues an agent from its journal, or spawns it if it is told to and the journal holds
//! no such agent. They differ in the same way.

use std::mem::discriminant;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;

use futures::TryStreamExt;
use serde::Deserialize;
use serde::Serialize;

use crate::after::After;
use crate::agent::Agent;
use crate::agent::AgentHandle;
use crate::call_agent::Ended;
use crate::content::Message;
use crate::cx::Cx;
use crate::depth::checked_messages;
use crate::depth::checked_params;
use crate::driver::Driver;
use crate::driver::Facts;
use crate::driver::Launch;
use crate::driver::ROOT;
use crate::driver::Resumed;
use crate::driver::Start;
use crate::driver::Under;
use crate::driver::start_pump;
use crate::error::CancelCause;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::error::Result;
use crate::event::AgentFinished;
use crate::event::AgentSpawned;
use crate::foreign::Guarded;
use crate::harness::Harness;
use crate::harness::RuntimeShared;
use crate::id::AgentId;
use crate::journal::Record;
use crate::journal::Replay;
use crate::journal::append;
use crate::journal::check_needs;
use crate::journal::journal_error;
use crate::journal::replay;
use crate::last_run::LastRun;
use crate::lineage::Lineage;
use crate::mailbox::InboxReservation;
use crate::middleware::SpawnReq;
use crate::middleware::compose;
use crate::provider::UsageMeter;
use crate::router::Route;
use crate::session::Session;
use crate::subscription::Event;
use crate::terminal::ContextUpdateTerminal;
use crate::tool::ToolSet;
use crate::watched::Signal;

/// What a sub-agent spawned with [`Cx::spawn`](crate::Cx::spawn), or resumed with
/// [`Cx::resume`](crate::Cx::resume), runs under, and so what ends it.
/// Cancelling the spawning agent cancels a sub-agent of any lifetime but `Detached`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifetime {
    /// The call the `Cx` was handed to: a tool call, model call or context update. When the call
    /// ends, the sub-agent is cancelled, and the call's result waits until it has finished. An
    /// agent's own `Cx`, as its policy holds, belongs to no call: spawning through it with
    /// `Call` fails with [`Error::InvalidSpawn`].
    Call,
    /// The spawning agent, which cancels the sub-agent and waits for it when it finishes.
    Agent,
    /// The runtime: the sub-agent keeps its place in the tree (its lineage names its parent) but
    /// outlives the call and the agent that spawned it, and only its own cancel or shutdown stops
    /// it. A root agent and a resumed agent run this way.
    Detached,
}

/// What a [`SpawnBuilder`] spawns from.
#[derive(Clone, Copy)]
enum Spawner<'a> {
    /// A root agent of this runtime.
    Harness(&'a Harness),
    /// A sub-agent of the agent this `Cx` belongs to.
    Cx(&'a Cx, Lifetime),
}

/// Where a new agent sits in the agent tree.
struct Parent {
    lineage: Lineage,
    lifetime: Lifetime,
    /// The scope that ends it. `None` under the runtime.
    under: Option<Under>,
    /// The parent's tool use that spawned it.
    tool_use: Option<String>,
    /// The parent's usage, which it counts toward.
    usage: Option<Arc<UsageMeter>>,
}

impl Parent {
    /// The runtime, for an agent with `lineage`.
    fn runtime(lineage: Lineage) -> Self {
        let lifetime = Lifetime::Detached;
        Self { lineage, lifetime, under: None, tool_use: None, usage: None }
    }

    /// The agent `cx` belongs to, for a sub-agent under `lifetime`.
    fn agent(cx: &Cx, lifetime: Lifetime) -> Result<Self> {
        let scope = match lifetime {
            Lifetime::Detached => None,
            Lifetime::Agent => Some(ROOT),
            Lifetime::Call if cx.is_agents_own() => {
                return Err(Error::InvalidSpawn(
                    "Lifetime::Call through an agent's own Cx, which belongs to no call".into(),
                ));
            }
            Lifetime::Call => Some(cx.scope()),
        };
        let under = match scope {
            Some(scope) => Some(cx.driver().under(scope).map_err(CancelCause::from)?),
            None => None,
        };
        Ok(Self {
            lineage: cx.child_lineage(),
            lifetime,
            under,
            tool_use: cx.tool_use_id().map(str::to_string),
            usage: Some(cx.facts().usage.clone()),
        })
    }
}

/// The error an abandoned agent's `AgentFinished` holds.
const ABANDONED: &str = "abandoned: finished without running after its process stopped";

/// See [`Harness::abandon`].
pub(crate) async fn abandon(runtime: &Arc<RuntimeShared>, id: AgentId) -> Result<()> {
    // Held until the `AgentFinished` is journaled, so nothing in this runtime resumes the agent
    // meanwhile.
    let claim = claim(runtime, id).await?;
    let records = load_records(runtime, id).await?;
    check_needs(&records)?;
    if !LastRun::of(&records).is_some_and(|run| run.has_work_left()) {
        return Err(Error::AlreadyFinished(id));
    }
    let finished = Arc::new(Event::from(AgentFinished {
        agent: id,
        message: None,
        error: Some(ABANDONED.into()),
        error_kind: Some(ErrorKind::Other),
        cancel_cause: None,
    }));
    let (rt, running) = (runtime.clone(), runtime.enter()?);
    // On a task, so that subscribers get the event if the journal does, whoever drops this.
    let write = async move {
        // The runtime closes its journal and subscriptions only once `running` is dropped.
        let held = (claim, running);
        append(rt.journal(), vec![finished.clone()]).await?;
        held.0.driver().finish_unstarted(finished);
        Ok(())
    };
    let written = crate::executor::spawn(&**runtime.executor(), write).await;
    written.map_err(|_| Error::Journal("the journal write's task did not finish".into()))?
}

/// Claim `id`, to continue or finish its agent. A start of it that was given up is not in the way
/// but while it is cleared away, which this waits for. Fails with [`Error::DuplicateAgent`] when
/// anything else is registered there, and with [`Error::ShutDown`] once a shutdown begins.
async fn claim(runtime: &Arc<RuntimeShared>, id: AgentId) -> Result<InboxReservation> {
    loop {
        match runtime.reserve_inbox_at(id) {
            Err(Error::DuplicateAgent(_)) => {}
            claimed => return claimed,
        }
        let driver = match runtime.router.route(id) {
            Ok(Route::Agent(driver)) if driver.is_given_up() => driver,
            Ok(_) => return Err(Error::DuplicateAgent(id)),
            // It has ended since.
            Err(_) => continue,
        };
        tokio::select! {
            biased;
            () = runtime.stopping.wait() => return Err(Error::ShutDown),
            () = driver.over.wait() => {}
        }
    }
}

/// The latest context checkpoint of `id` and what follows it, or all its records. Fails with
/// [`Error::NotJournaled`] when there are none, and with [`Error::ShutDown`] once a shutdown
/// begins.
async fn load_records(runtime: &RuntimeShared, id: AgentId) -> Result<Vec<Record>> {
    let records = tokio::select! {
        biased;
        () = runtime.stopping.wait() => return Err(Error::ShutDown),
        records = runtime.journal().load_resume(id).try_collect::<Vec<_>>() => records,
    };
    match records {
        Ok(records) if records.is_empty() => Err(Error::NotJournaled(id)),
        Ok(records) => Ok(records),
        Err(error) => Err(journal_error(error)),
    }
}

/// The lineage the agent of `records` was first spawned with, unless they hold no start of it.
/// Checkpoints carry it even when earlier spawn records are skipped.
fn first_lineage(records: &[Record]) -> Option<Lineage> {
    records.iter().find_map(|r| match &*r.event {
        Event::ContextCheckpoint(checkpoint) => Some(checkpoint.lineage.clone()),
        Event::AgentSpawned(spawned) => Some(spawned.lineage.clone()),
        _ => None,
    })
}

/// What a resume read of its agent.
pub(crate) struct Resume {
    replay: Replay,
    /// The sequence of the newest record read.
    after: Option<u64>,
}

/// Someone waits for a spawn, until this is dropped.
#[derive(Default)]
struct Waited(Arc<Signal>);

impl Drop for Waited {
    fn drop(&mut self) {
        let mut after = After::default();
        self.0.fire(&mut after);
        after.run();
    }
}

/// What a start fails with once what was to end the new agent, a scope of `parent`, has stopped.
fn stop_error(parent: &Driver) -> Error {
    parent.stop_cause().map_or(Error::Cancelled, |cause| CancelCause::from(cause).into())
}

/// Runs the runtime's spawn middleware, then the child agent's, then [`start`]. Fails with
/// [`Error::ShutDown`] once the runtime is shutting down. Stops waiting as soon as what would end
/// the new agent does: an agent that has started by then runs on, to be stopped by the same.
async fn run_spawn(
    runtime: &Arc<RuntimeShared>,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    resume: Option<Resume>,
    parent: Parent,
    inbox: Option<InboxReservation>,
) -> Result<AgentHandle> {
    if runtime.is_shutting_down() {
        return Err(Error::ShutDown);
    }
    let chain = compose(&runtime.spawn_mw, &agent.spawn_mw, runtime.spawn_terminal.clone());
    let (live, live_agent_count) = runtime.reserve_live();
    let parents = parent.under.as_ref().map(|under| (under.driver().clone(), under.stopped()));
    let failed = Arc::<OnceLock<_>>::default();
    let waited = Waited::default();
    let req = SpawnReq {
        agent,
        seed,
        resume,
        lineage: parent.lineage,
        lifetime: parent.lifetime,
        tool_use: parent.tool_use,
        parent_usage: parent.usage,
        live_agent_count,
        inbox,
        under: parent.under,
        runtime: runtime.clone(),
        live,
        over: waited.0.clone(),
        failed: failed.clone(),
    };
    let stopped = async {
        let Some((parent, stopped)) = &parents else {
            runtime.stopping.wait().await;
            return Error::ShutDown;
        };
        stopped.signal().wait().await;
        stop_error(parent)
    };
    let error = tokio::select! {
        biased;
        spawned = chain.run(req) => match spawned {
            Err(error) if error.ends_agent() => error,
            spawned => return spawned,
        },
        error = stopped => return Err(error),
    };
    // What the start failed with, or what ends the new agent, is told as it is.
    match &parents {
        _ if failed.get() == Some(&discriminant(&error)) => Err(error),
        None if runtime.is_shutting_down() => Err(Error::ShutDown),
        Some((parent, stopped)) if parent.stop_cause().is_some() || stopped.signal().is_fired() => {
            Err(stop_error(parent))
        }
        _ => Err(error.of_chain()),
    }
}

/// Starts the agent `req` describes. Returns once its spawn is journaled and its policy runs. Once
/// nobody waits for the spawn, as when a middleware runs this on a task of its own, it is given up
/// as a dropped one is.
pub(crate) async fn start(req: SpawnReq) -> Result<AgentHandle> {
    let SpawnReq {
        agent,
        seed,
        resume,
        lineage,
        lifetime,
        tool_use,
        parent_usage,
        live_agent_count: _,
        failed: _,
        over,
        inbox,
        under,
        runtime,
        live,
    } = req;
    let tools = Arc::new(ToolSet::of(agent.tools)?);
    let params = checked_params(agent.params, "the agent's model params")
        .map_err(|e| Error::InvalidSpawn(e.to_string()))?;
    let seed =
        checked_messages(seed, "the seed").map_err(|e| Error::InvalidSpawn(e.to_string()))?;
    let reservation = inbox.unwrap_or_else(|| runtime.reserve_inbox());
    let driver = reservation.driver().clone();
    let id = driver.id;

    let mut instructions = agent.instructions.map(|text| Arc::new(Message::system(text)));
    let mut brought = seed.len();
    let mut after = None;
    let resumed = resume.map(|resume| {
        let Replay { ids, entries, history, last_reply } = resume.replay;
        after = resume.after;
        // Into an empty history they go as its first message, like a new agent's.
        let instructions = match history.first() {
            Some(first) => instructions.take().filter(|instructions| instructions != first),
            None => None,
        };
        Resumed { ids, entries, history, last_reply, instructions }
    });
    if resumed.is_none() {
        brought += usize::from(instructions.is_some());
    }
    let seed: Vec<Arc<Message>> = instructions.into_iter().chain(seed).collect();

    let facts = Arc::new(Facts {
        name: agent.name.clone(),
        lineage: lineage.clone(),
        lifetime,
        keep_parked: agent.keep_parked_calls,
        usage: Arc::new(UsageMeter::new(parent_usage.as_ref())),
        tools,
        tool_chain: compose(&runtime.tool_mw, &agent.tool_mw, runtime.tool_terminal.clone()),
        calls: AtomicU64::new(0),
    });
    let spawned = AgentSpawned {
        agent: id,
        lineage,
        policy: agent.policy.name().into_owned(),
        name: agent.name,
        resumed: resumed.is_some(),
        after,
        tool_use,
        lifetime: Some(lifetime),
    };
    let context_chain =
        compose(&runtime.context_mw, &agent.context_mw, Arc::new(ContextUpdateTerminal));
    let model_chain = compose(&runtime.model_mw, &agent.model_mw, runtime.model_terminal.clone());
    let cx = Cx::for_agent(&driver, &facts);
    let session = Session::new(cx, agent.provider, params, context_chain, model_chain);
    let launch = Launch {
        facts: facts.clone(),
        start: Start { policy: agent.policy, session: Guarded::new(session), brought },
        spawned,
        seed,
        resumed,
        live,
        running: runtime.enter()?,
    };
    if over.is_fired() {
        return Err(Error::Cancelled);
    }
    let started = driver.launch(&runtime, launch, under)?;
    start_pump(&driver);
    let started = tokio::select! {
        biased;
        started = started => started,
        () = over.wait() => return Err(Error::Cancelled),
    };
    if let Err(error) = started {
        // So that its id is free again when this returns.
        driver.over.wait().await;
        return Err(error);
    }
    Ok(AgentHandle::new(driver, facts))
}

/// Builder for a pending spawn. Constructed by
/// [`Harness::spawn`](crate::harness::Harness::spawn) or
/// [`Cx::spawn`](crate::cx::Cx::spawn). Optionally build the seed with
/// [`prompt`](Self::prompt) and [`seed`](Self::seed), and set [`inbox`](Self::inbox), then call
/// [`execute`](Self::execute) to spawn.
///
/// The seed starts the agent's history, after the agent's
/// [`instructions`](crate::Agent::instructions), and is journaled with its `AgentSpawned`. It may
/// be empty, as for an agent that waits for deliveries.
pub struct SpawnBuilder<'a> {
    spawner: Spawner<'a>,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    inbox: Option<&'a InboxReservation>,
}

impl<'a> SpawnBuilder<'a> {
    pub(crate) fn root(harness: &'a Harness, agent: Agent) -> Self {
        Self::new(Spawner::Harness(harness), agent)
    }

    pub(crate) fn sub_agent(cx: &'a Cx, agent: Agent, lifetime: Lifetime) -> Self {
        Self::new(Spawner::Cx(cx, lifetime), agent)
    }

    fn new(spawner: Spawner<'a>, agent: Agent) -> Self {
        Self { spawner, agent, seed: Vec::new(), inbox: None }
    }

    /// Append a user message built from `prompt` to the seed.
    pub fn prompt(mut self, p: impl Into<String>) -> Self {
        self.seed.push(Arc::new(Message::user(p)));
        self
    }

    /// Append `messages` to the seed.
    pub fn seed(mut self, messages: Vec<Arc<Message>>) -> Self {
        self.seed.extend(messages);
        self
    }

    /// Spawn the agent into a [`InboxReservation`], reserved under a fresh id or a chosen one.
    /// The agent takes the reservation's id, so sends to that id made before the spawn reach it.
    /// See [`InboxReservation`] for what a failed spawn leaves and when a spawn into it fails.
    pub fn inbox(mut self, m: &'a InboxReservation) -> Self {
        self.inbox = Some(m);
        self
    }

    /// Spawn the agent. Returns the [`AgentHandle`] for the new agent. Fails with
    /// [`Error::ShutDown`] once [`Harness::shutdown`] has been called, as
    /// [`Cx::spawn`](crate::Cx::spawn) says for a sub-agent, and, journaling nothing, with:
    ///
    /// - [`Error::AlreadyJournaled`] when the journal already holds records of the reservation's id
    /// - [`Error::InvalidTools`] when the agent's tools cannot form a [`ToolSet`]
    /// - [`Error::InvalidSpawn`] when a history cannot start with the seed, when the seed or the
    ///   model params nest more than 127 levels deep, or as [`InboxReservation`] says
    ///
    /// Fails with [`Error::Journal`] when writing the agent's start fails. The journal may hold it
    /// nevertheless, seed included. As it may, an `AgentFinished` is then written, which the
    /// journal can hold without the start. To go on with an id you chose, resume it with the seed
    /// given to [`or_spawn`](ResumeBuilder::or_spawn), which uses it if the start was not kept.
    ///
    /// Dropping the future before the agent's `AgentSpawned` is being journaled gives the spawn up
    /// and journals nothing. Dropped later, the agent starts and runs as it would have.
    pub async fn execute(self) -> Result<AgentHandle> {
        let Self { spawner, agent, seed, inbox } = self;
        let inbox = inbox.map(InboxReservation::share);
        match spawner {
            Spawner::Harness(harness) => {
                let parent = Parent::runtime(Lineage::root());
                run_spawn(&harness.shared, agent, seed, None, parent, inbox).await
            }
            Spawner::Cx(cx, lifetime) => {
                let parent = Parent::agent(cx, lifetime)?;
                run_spawn(cx.runtime(), agent, seed, None, parent, inbox).await
            }
        }
    }
}

/// Builder for continuing an agent from its journal. Constructed by
/// [`Harness::resume`](crate::Harness::resume) or [`Cx::resume`](crate::Cx::resume). Optionally
/// give the agent new input with [`prompt`](Self::prompt) and [`seed`](Self::seed), then call
/// [`execute`](Self::execute).
///
/// The resumed agent takes the id it is resumed from and the lineage of its first
/// `AgentSpawned`, and starts from its [`history`](crate::history) in the journal, which is not
/// journaled again. If that history ends with tool uses that have no results (the agent stopped
/// mid-dispatch), a tool message answering each is appended and journaled: with the result its
/// tool recovers from the journal ([`Tool::recover`](crate::Tool::recover)), or an
/// `unknown outcome` error result. Changed [`instructions`](crate::Agent::instructions) are then
/// applied with a context checkpoint, and the seed, if any, follows. Its lifetime turn counter is
/// restored independently of the number of messages retained in checkpoint context. It reads the
/// journal with `Journal::load_resume`. Resumed with `Harness::resume` it runs under the runtime,
/// whatever its lineage, and with `Cx::resume` under the agent or the call of that `Cx`.
///
/// With [`or_spawn`](Self::or_spawn), an agent that the journal does not hold is spawned instead.
///
/// Give it the tools it had, in the same order. A provider that
/// [binds reasoning](crate::without_bound_thinking) to what came before it, the tools included,
/// refuses a request in which they differ, unless it is told to drop that reasoning.
pub struct ResumeBuilder<'a> {
    spawner: Spawner<'a>,
    id: AgentId,
    agent: Agent,
    seed: Vec<Arc<Message>>,
    first: Option<Vec<Arc<Message>>>,
}

/// What a resume came to.
pub(crate) enum Started {
    Runs(AgentHandle),
    Ended(Ended),
}

impl<'a> ResumeBuilder<'a> {
    pub(crate) fn root(harness: &'a Harness, id: AgentId, agent: Agent) -> Self {
        Self::new(Spawner::Harness(harness), id, agent)
    }

    pub(crate) fn sub_agent(cx: &'a Cx, id: AgentId, agent: Agent, lifetime: Lifetime) -> Self {
        Self::new(Spawner::Cx(cx, lifetime), id, agent)
    }

    fn new(spawner: Spawner<'a>, id: AgentId, agent: Agent) -> Self {
        Self { spawner, id, agent, seed: Vec::new(), first: None }
    }

    /// Append a user message built from `prompt` to the seed.
    pub fn prompt(mut self, p: impl Into<String>) -> Self {
        self.seed.push(Arc::new(Message::user(p)));
        self
    }

    /// Append `messages` to the seed.
    pub fn seed(mut self, messages: Vec<Arc<Message>>) -> Self {
        self.seed.extend(messages);
        self
    }

    /// If the journal holds no start of the agent, start it as a new agent at this id: a root agent
    /// with `Harness::resume`, and a sub-agent, as `Cx::spawn` does, with `Cx::resume`. Its history
    /// begins with `first`, after the agent's [`instructions`](crate::Agent::instructions)
    /// and before what [`prompt`](Self::prompt) and [`seed`](Self::seed) bring. `first` is not used
    /// for an agent that is resumed. Given again, it is appended to.
    ///
    /// An agent whose start failed to be written has none, though the journal may hold an
    /// `AgentFinished` of it; see [`SpawnBuilder::execute`].
    ///
    /// [`execute`](Self::execute) then does not fail with [`Error::NotJournaled`], and fails with
    /// [`Error::StaleResume`] also when the agent was started after the journal was read. That is
    /// the last write of a process that has died, or another runtime that runs the agent. Only the
    /// program can know which: with a journal that lets the newest resume take an agent, as the
    /// PostgreSQL one does, executing this again takes the agent from that runtime.
    pub fn or_spawn(mut self, first: Vec<Arc<Message>>) -> Self {
        self.first.get_or_insert_default().extend(first);
        self
    }

    /// Resume the agent. Returns the [`AgentHandle`] for it.
    ///
    /// Fails with [`Error::DuplicateAgent`] while the id is registered (the agent is still
    /// running or its inbox is reserved), but waits for a start of it that was dropped before it
    /// journaled anything to be cleared away. Fails with [`Error::NotJournaled`] when the journal
    /// holds nothing for it, and with [`Error::ShutDown`] once [`Harness::shutdown`] has been
    /// called. Fails with [`Error::InvalidTools`] and [`Error::InvalidSpawn`], journaling nothing,
    /// for tools, params and a seed that [`SpawnBuilder::execute`] refuses, the seed judged as what
    /// follows the restored history, and as [`Cx::resume`] says for its own. Also fails with
    /// [`Error::StaleResume`], journaling nothing, when another runtime sharing the journal
    /// wrote to the agent or removed it after this resume read it; resuming again reads its
    /// current records. It fails with [`Error::HeldElsewhere`], journaling nothing, when the
    /// journal refuses it because another runtime runs the agent, as the SQLite journal does.
    ///
    /// Fails with [`Error::Journal`] when reading the agent's records fails, which journals
    /// nothing, and when writing its start fails, which may have journaled it. All a resume appends
    /// is that one write, and nothing more is written after it fails: another runtime may have
    /// resumed the agent by then. After either, resume the agent again, which reads what the
    /// journal holds by then. If the write was kept, a seed given again is in the history
    /// twice. Records that break a rule of the history, or that this build cannot read, fail
    /// every resume with `Error::Journal`.
    ///
    /// Dropping the future before that write is being made gives the resume up and journals
    /// nothing; [`Tool::recover`](crate::Tool::recover) is stopped. Dropped later, the agent starts
    /// and runs as it would have.
    pub async fn execute(self) -> Result<AgentHandle> {
        match self.start(false).await? {
            Started::Runs(handle) => Ok(handle),
            Started::Ended(_) => unreachable!("only asked for with `unless_ended`"),
        }
    }

    /// Resume the agent, or with `unless_ended` return how its last run ended, if it has and was
    /// not stopped.
    pub(crate) async fn start(self, unless_ended: bool) -> Result<Started> {
        let Self { spawner, id, agent, mut seed, first } = self;
        let (shared, mut parent) = match spawner {
            Spawner::Harness(harness) => (&harness.shared, Parent::runtime(Lineage::root())),
            Spawner::Cx(cx, lifetime) => (cx.runtime(), Parent::agent(cx, lifetime)?),
        };
        // Claim the id before reading its journal, so nothing in this runtime appends to it
        // between the read and the claim. The journal refuses the resume's `AgentSpawned` if
        // another runtime has appended since.
        let read = async {
            let reservation = claim(shared, id).await?;
            let records = match load_records(shared, id).await {
                Err(Error::NotJournaled(_)) if first.is_some() => Vec::new(),
                records => records?,
            };
            Ok::<_, Error>((reservation, records))
        };
        let (reservation, records) = match &parent.under {
            None => read.await?,
            Some(under) => {
                let stopped = under.stopped();
                tokio::select! {
                    biased;
                    () = stopped.signal().wait() => return Err(stop_error(under.driver())),
                    read = read => read?,
                }
            }
        };
        if let Some(mut first) = first
            && records.iter().all(|record| matches!(&*record.event, Event::AgentFinished(_)))
        {
            first.append(&mut seed);
            seed = first;
        }
        if records.is_empty() {
            let spawned = run_spawn(shared, agent, seed, None, parent, Some(reservation)).await;
            return spawned.map(Started::Runs).map_err(|error| match error {
                Error::AlreadyJournaled(at) if at == id => Error::StaleResume(id),
                error => error,
            });
        }
        if let Some(lineage) = first_lineage(&records) {
            if matches!(spawner, Spawner::Cx(..)) && lineage != parent.lineage {
                return Err(Error::InvalidSpawn(format!(
                    "agent {id} is not this agent's sub-agent"
                )));
            }
            parent.lineage = lineage;
        }
        if unless_ended && let Some(ended) = Ended::of(id, &records)? {
            return Ok(Started::Ended(ended));
        }
        let after = records.last().map(|record| record.seq);
        let resume = Resume { replay: replay(&records, Some(id))?, after };
        let resumed = run_spawn(shared, agent, seed, Some(resume), parent, Some(reservation)).await;
        resumed.map(Started::Runs)
    }
}
