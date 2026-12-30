//! What a simulated run does: its agents and their scripts, what clients do to them, which
//! operations fail, and in which order tasks run. A seed generates one, and a run depends on
//! nothing else, so a plan written out as JSON replays the run after the generator has changed.

use std::collections::BTreeMap;

use harness_core::Lifetime;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::rng::Rng;
use crate::sched::Order;
use crate::sched::Schedule;

/// Virtual time, in microseconds.
pub type Micros = u64;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub schedule: Schedule,
    pub agents: Vec<AgentPlan>,
    /// Each client is a task outside any agent, which does its acts in order.
    pub clients: Vec<Vec<Act>>,
    #[serde(default)]
    pub faults: Faults,
    #[serde(default)]
    pub recovery: Recovery,
}

/// What the process does with the agents its journal holds open when it starts again after a crash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Recovery {
    /// Abandon each rather than resume it.
    pub abandon: bool,
    /// Resume each with instructions of this version rather than its own.
    pub instructions: Option<u8>,
    pub prompt: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentPlan {
    pub policy: PolicyPlan,
    #[serde(default)]
    pub seed: Seed,
    /// The version of its instructions, if it has any.
    #[serde(default)]
    pub instructions: Option<u8>,
    /// What the model answers to each call, in order; after the last, a plain answer.
    #[serde(default)]
    pub replies: Vec<Reply>,
    /// Number tool-use ids from 0 in every reply, as some providers do.
    #[serde(default)]
    pub ids_per_reply: bool,
    #[serde(default)]
    pub tools_at_once: usize,
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Context middleware compacts a history of more than this many messages.
    #[serde(default)]
    pub compact_over: Option<usize>,
    /// What context middleware does before each update.
    #[serde(default)]
    pub in_context: Vec<Act>,
    /// What model middleware does before each call.
    #[serde(default)]
    pub in_model: Vec<Act>,
    /// Its calls may park, and the parked ones stay open when it stops.
    #[serde(default)]
    pub keeps_parked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PolicyPlan {
    Chat,
    Structured,
    Service {
        batch: bool,
    },
    Collaborative {
        finish: bool,
    },
    /// A policy written against core alone, which makes these moves in order.
    Moves(Vec<Move>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Seed {
    #[default]
    Prompt,
    Empty,
    /// Holds a finished exchange with a tool call.
    Exchange,
    /// Holds a tool use no result answers, followed by a user message.
    OpenCall,
    /// Starts with a result that answers no tool use.
    OrphanResult,
    /// Holds a value that nests too deep to be kept.
    TooDeep,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reply {
    pub wait: Micros,
    /// Pieces of text streamed before the reply, this long apart.
    pub deltas: u8,
    pub calls: Vec<Call>,
    pub stop: Stop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stop {
    /// `ToolUse` for a reply with calls, `EndTurn` for one without.
    #[default]
    Usual,
    MaxTokens,
    Pause,
    Refusal,
    /// An answer [`StructuredOutput`](harness_policies::StructuredOutput) rejects.
    Unusable,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Call {
    pub tool: ToolName,
    pub acts: Vec<Act>,
    /// Whether the tool recovers a result after a restart.
    pub recovers: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolName {
    #[default]
    Act,
    /// The tool a collaborative agent finishes on.
    Finish,
    /// A tool the agent does not have.
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum To {
    /// The latest agent spawned from this entry of [`Plan::agents`].
    Agent(usize),
    Parent,
    Me,
    /// The endpoint the clients share, which answers requests.
    Clients,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Note {
    None,
    Text,
    /// Holds a tool use.
    Call,
    /// Holds a value that nests too deep to be kept.
    TooDeep,
}

/// Something a client, a tool, a middleware or a policy does. One that makes no sense for whoever
/// is asked to do it, such as a shutdown by a tool, does nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Act {
    Wait(Micros),
    Record,
    Emit,
    /// Records an event that nests too deep to be kept, and emits it.
    RecordTooDeep,
    /// Waits this long by `Cx::sleep`.
    Sleep(Micros),
    /// Waits this long for a delivery through the `Cx`, taking none.
    AwaitDelivery(Micros),
    /// Does these acts, dropped after `give_up`, with the tool call parked.
    Park {
        acts: Vec<Act>,
        give_up: Option<Micros>,
    },
    Send(To),
    /// Waits for the reply this long, or as long as the recipient runs.
    Request {
        to: To,
        wait: Option<Micros>,
    },
    Interrupt {
        to: To,
        note: Note,
    },
    /// Interrupts the work that serves a delivery `to` accepted, `back` before the latest.
    InterruptDelivery {
        to: To,
        back: usize,
        note: Note,
    },
    Cancel(To),
    CloseInbox(To),
    Spawn {
        agent: usize,
        lifetime: Lifetime,
        /// Drop the spawn after this long.
        give_up: Option<Micros>,
        /// Then join it for at most this long.
        join: Option<Micros>,
        #[serde(default)]
        reserve: bool,
    },
    Join {
        agent: usize,
        wait: Micros,
    },
    /// Calls a tool that does these acts.
    Invoke(Vec<Act>),
    /// Hands the call's cancel token to work outside the call.
    HoldToken,
    /// Does these acts on a task of its own.
    Background(Vec<Act>),
    Fail,
    Panic,
    Resume {
        agent: usize,
        give_up: Option<Micros>,
        instructions: Option<u8>,
        #[serde(default)]
        prompt: bool,
        /// In a second runtime that shares the journal.
        #[serde(default)]
        elsewhere: bool,
    },
    Abandon {
        agent: usize,
    },
    Shutdown,
    DropHarness,
}

/// One step of a [`PolicyPlan::Moves`] policy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Move {
    /// Build a request and step.
    Step,
    /// The same, dropped after this long.
    StepFor(Micros),
    /// Call, wait as for an approval, then dispatch.
    CallThenDispatch(Micros),
    /// Call, sample the same request again, then dispatch even if the sampling was interrupted.
    CallSampleDispatch,
    /// Draw this many replies at once and append none.
    Sample(usize),
    /// Step, and at the same time wait this long for a delivery.
    StepAndWatch(Micros),
    /// Take a delivery if one comes in time, and append it.
    Receive(Micros),
    /// Take a delivery if one comes in time, and discard it.
    Discard(Micros),
    /// Take each delivery that is there already, up to this many, and append it.
    TryReceive(usize),
    /// Wait this long for a delivery through the agent's `Cx`, taking none.
    WaitThroughCx(Micros),
    /// Append this reply, as one of a call made elsewhere, and dispatch its tool uses.
    AppendReply(Reply),
    PushUser,
    PushTooDeep,
    PushOrphanResult,
    PushEmptyResults,
    /// Checkpoint the latest part of the history.
    Compact,
    /// Do that, and at the same time wait this long for a delivery.
    CompactAndWatch(Micros),
    /// Go on after `Error::Interrupted` rather than fail; a policy fails by default.
    IgnoreInterrupts,
    /// Something any code with the agent's `Cx` can do.
    Do(Act),
    Panic,
}

/// Which operations go wrong. An operation is named by what it is, whose it is and how many of
/// those came before it, such as `append a0 3`, so removing one part of a plan leaves the faults
/// of the others in place.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Faults {
    Drawn { seed: u64, rates: Rates },
    Listed(BTreeMap<String, Fault>),
}

impl Default for Faults {
    fn default() -> Self {
        Faults::Listed(BTreeMap::new())
    }
}

/// The share of operations of each kind that go wrong.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rates {
    pub journal: f64,
    pub load: f64,
    pub provider: f64,
    pub model: f64,
    pub tool: f64,
    pub recover: f64,
    /// For any operation: the process stops, or someone stops the agent or drops a future, there.
    pub crash: f64,
    pub stop: f64,
}

/// Which kind of operation; see [`Faults`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Io {
    Append,
    Load,
    Reply,
    Model,
    Tool,
    Recover,
}

/// How much of an append that fails is in the journal: nothing or, as for any append, the whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kept {
    #[serde(alias = "Part")]
    None,
    All,
}

/// Whether something happens as an operation starts or once it has taken effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum At {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    /// Takes this long before and after it takes effect.
    Slow(Micros, Micros),
    /// An append or a load fails, and the append may have kept its events.
    Fail(Kept),
    /// This append and every later one fails.
    Down,
    Panic,
    /// Never ends by itself.
    Hang,
    /// A model call fails before any text.
    Error,
    /// A model call fails after some text.
    CutOff,
    /// A stream ends with no reply.
    NoReply,
    /// A reply whose tool uses all have one id.
    SameIds,
    /// Middleware returns the reply as a user message.
    OtherRole,
    /// A reply, or the result of a tool, nests too deep to be kept.
    TooDeep,
    Crash(Kept),
    Cancel(At),
    Interrupt(At),
    Shutdown(At),
    /// The future that waits for the operation, or for one it is part of, is dropped.
    Abandoned(At),
}

impl Io {
    pub const ALL: [Io; 6] = [Io::Append, Io::Load, Io::Reply, Io::Model, Io::Tool, Io::Recover];

    pub fn name(self) -> &'static str {
        match self {
            Io::Append => "append",
            Io::Load => "load",
            Io::Reply => "reply",
            Io::Model => "model",
            Io::Tool => "tool",
            Io::Recover => "recover",
        }
    }

    /// The kind of the operation named `key`.
    pub fn of(key: &str) -> Io {
        let name = key.split(' ').next().unwrap_or_default();
        *Io::ALL.iter().find(|io| io.name() == name).expect("a key starts with its kind")
    }

    /// The ways it alone can fail.
    pub fn failures(self) -> Vec<Fault> {
        use Fault::*;
        match self {
            Io::Append => vec![
                Fail(Kept::None),
                Fail(Kept::All),
                Down,
                Panic,
                Slow(0, 100),
                Slow(100, 0),
                Slow(5_000, 20),
            ],
            Io::Load => vec![Fail(Kept::None), Slow(100, 0), Slow(0, 100)],
            Io::Reply => vec![Error, CutOff, NoReply, SameIds, TooDeep, Hang, Slow(100, 0)],
            Io::Model => vec![OtherRole, Slow(20, 0)],
            Io::Tool => vec![Panic, Error, TooDeep, Hang, Slow(100, 0)],
            Io::Recover => vec![Panic, Hang, Slow(100, 0)],
        }
    }

    /// The ways the program around it can be cut short there.
    pub fn cuts(self) -> Vec<Fault> {
        use Fault::*;
        let mut cuts = vec![Crash(Kept::None)];
        if self == Io::Append {
            cuts.push(Crash(Kept::All));
        }
        for at in [At::Start, At::End] {
            cuts.extend([Cancel(at), Interrupt(at), Shutdown(at), Abandoned(at)]);
        }
        cuts
    }
}

impl Rates {
    /// The chance that an operation of kind `io` fails.
    pub fn failure(&self, io: Io) -> f64 {
        match io {
            Io::Append => self.journal,
            Io::Load => self.load,
            Io::Reply => self.provider,
            Io::Model => self.model,
            Io::Tool => self.tool,
            Io::Recover => self.recover,
        }
    }
}

impl Plan {
    /// The plan of `seed`.
    pub fn generate(seed: u64) -> Self {
        let mut g = Generator { rng: Rng::new(seed), agents: 0, depth: 0, parks: false };
        g.plan(seed)
    }

    /// The plan as JSON, without the fields that have their default value.
    pub fn to_json(&self) -> String {
        let mut value = serde_json::to_value(self).expect("a plan is plain data");
        let mut paths = Vec::new();
        fields(&value, String::new(), &mut paths);
        for path in paths {
            let Some((parent, name)) = path.rsplit_once('/') else { continue };
            let mut without = value.clone();
            // An outer field may have gone with this one in it.
            let Some(parent) = without.pointer_mut(parent) else { continue };
            parent.as_object_mut().expect("it has a field").remove(name);
            if serde_json::from_value::<Plan>(without.clone()).is_ok_and(|plan| plan == *self) {
                value = without;
            }
        }
        value.to_string()
    }

    /// Whether every act names an agent there is.
    pub fn is_valid(&self) -> bool {
        let agents = self.agents.len();
        let all = |acts: &[Act]| acts.iter().all(|act| act.is_valid(agents));
        let agent = |agent: &AgentPlan| {
            let moves = match &agent.policy {
                PolicyPlan::Moves(moves) => &moves[..],
                _ => &[],
            };
            let calls = agent.replies.iter().flat_map(|reply| &reply.calls);
            all(&agent.in_context)
                && all(&agent.in_model)
                && calls.into_iter().all(|call| all(&call.acts))
                && moves.iter().all(|made| match made {
                    Move::Do(act) => act.is_valid(agents),
                    Move::AppendReply(reply) => reply.calls.iter().all(|call| all(&call.acts)),
                    _ => true,
                })
        };
        self.clients.iter().all(|acts| all(acts)) && self.agents.iter().all(agent)
    }
}

/// The JSON pointers of every object field in `value`, outer ones first.
fn fields(value: &Value, at: String, paths: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (name, field) in object {
                let path = format!("{at}/{name}");
                paths.push(path.clone());
                fields(field, path, paths);
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                fields(item, format!("{at}/{i}"), paths);
            }
        }
        _ => {}
    }
}

impl Act {
    fn is_valid(&self, agents: usize) -> bool {
        match self {
            Act::Send(to)
            | Act::Request { to, .. }
            | Act::Interrupt { to, .. }
            | Act::InterruptDelivery { to, .. }
            | Act::Cancel(to)
            | Act::CloseInbox(to) => !matches!(to, To::Agent(agent) if *agent >= agents),
            Act::Spawn { agent, .. }
            | Act::Join { agent, .. }
            | Act::Resume { agent, .. }
            | Act::Abandon { agent } => *agent < agents,
            Act::Invoke(acts) | Act::Background(acts) | Act::Park { acts, .. } => {
                acts.iter().all(|act| act.is_valid(agents))
            }
            Act::Wait(_)
            | Act::Record
            | Act::Emit
            | Act::RecordTooDeep
            | Act::Sleep(_)
            | Act::AwaitDelivery(_)
            | Act::HoldToken
            | Act::Fail
            | Act::Panic
            | Act::Shutdown
            | Act::DropHarness => true,
        }
    }
}

/// Times come from a short list, so that events meant to be unrelated often coincide.
const TIMES: [Micros; 9] = [0, 0, 10, 10, 20, 50, 100, 1_000, 5_000];

struct Generator {
    rng: Rng,
    agents: usize,
    depth: usize,
    /// The calls of the agent being made may park.
    parks: bool,
}

impl Generator {
    fn time(&mut self) -> Micros {
        *self.rng.pick(&TIMES)
    }

    fn many<T>(&mut self, most: usize, mut one: impl FnMut(&mut Self) -> T) -> Vec<T> {
        let n = self.rng.below(most + 1);
        (0..n).map(|_| one(self)).collect()
    }

    fn maybe<T>(&mut self, n: usize, one: impl FnOnce(&mut Self) -> T) -> Option<T> {
        self.rng.one_in(n).then(|| one(self))
    }

    fn plan(&mut self, seed: u64) -> Plan {
        self.agents = 1 + self.rng.below(4);
        let agents = (0..self.agents).map(|_| self.agent()).collect();
        let mut clients: Vec<Vec<Act>> =
            (0..1 + self.rng.below(3)).map(|_| self.many(6, Self::client_act)).collect();
        // Something runs.
        let first = Act::Spawn {
            agent: 0,
            lifetime: Lifetime::Detached,
            give_up: self.maybe(12, Self::time),
            join: None,
            reserve: self.rng.one_in(6),
        };
        clients[0].insert(0, first);
        if self.rng.one_in(3) {
            clients.push(self.burst());
        }
        Plan {
            schedule: self.schedule(),
            agents,
            clients,
            faults: Faults::Drawn { seed, rates: self.rates() },
            recovery: Recovery {
                abandon: self.rng.one_in(8),
                instructions: self.maybe(3, |g| g.rng.below(3) as u8),
                prompt: self.rng.one_in(3),
            },
        }
    }

    fn schedule(&mut self) -> Schedule {
        let order = match self.rng.below(5) {
            0 => Order::Fifo,
            1 | 2 => Order::Uniform,
            _ => Order::Priority,
        };
        let preempt = *self.rng.pick(&[0.0, 0.0, 0.001, 0.003, 0.01, 0.03]);
        let preempt_hot = if preempt > 0.0 { *self.rng.pick(&[0.0, 0.05, 0.2]) } else { 0.0 };
        Schedule { seed: self.rng.next_u64(), order, preempt, preempt_hot, at: Vec::new() }
    }

    fn rates(&mut self) -> Rates {
        const FAILURES: [f64; 8] = [0.0, 0.0, 0.0, 0.001, 0.01, 0.01, 0.05, 0.2];
        const CUTS: [f64; 6] = [0.0, 0.0, 0.0, 0.001, 0.01, 0.05];
        Rates {
            journal: *self.rng.pick(&FAILURES),
            load: *self.rng.pick(&FAILURES),
            provider: *self.rng.pick(&FAILURES),
            model: *self.rng.pick(&[0.0, 0.0, 0.0, 0.0, 0.01, 0.05]),
            tool: *self.rng.pick(&FAILURES),
            recover: *self.rng.pick(&FAILURES),
            crash: *self.rng.pick(&CUTS),
            stop: *self.rng.pick(&CUTS),
        }
    }

    fn agent(&mut self) -> AgentPlan {
        let policy = match self.rng.below(10) {
            0..=2 => PolicyPlan::Chat,
            3 => PolicyPlan::Structured,
            4 | 5 => PolicyPlan::Service { batch: self.rng.one_in(2) },
            6 => PolicyPlan::Collaborative { finish: self.rng.one_in(2) },
            _ => {
                let n = 1 + self.rng.below(6);
                PolicyPlan::Moves((0..n).map(|_| self.a_move()).collect())
            }
        };
        // The policy has to dispatch the calls it finds open, and the others do not.
        let keeps_parked = matches!(policy, PolicyPlan::Moves(_)) && self.rng.one_in(2);
        self.parks = keeps_parked;
        let idle = matches!(policy, PolicyPlan::Service { .. } | PolicyPlan::Collaborative { .. });
        let seed = match self.rng.below(40) {
            0 => Seed::OpenCall,
            1 => Seed::OrphanResult,
            2 if self.rng.one_in(2) => Seed::TooDeep,
            2..=4 => Seed::Exchange,
            n if n < 25 && idle => Seed::Empty,
            _ => Seed::Prompt,
        };
        AgentPlan {
            policy,
            seed,
            instructions: self.maybe(2, |_| 0),
            replies: self.many(4, Self::reply),
            ids_per_reply: self.rng.one_in(4),
            tools_at_once: 1 + self.rng.below(3),
            max_turns: self.maybe(8, |g| 1 + g.rng.below(3) as u32),
            compact_over: self.maybe(4, |g| 2 + g.rng.below(4)),
            in_context: self.maybe(12, |g| g.many(2, Self::tool_act)).unwrap_or_default(),
            in_model: self.maybe(12, |g| g.many(2, Self::tool_act)).unwrap_or_default(),
            keeps_parked,
        }
    }

    fn reply(&mut self) -> Reply {
        let calls = if self.rng.one_in(4) { Vec::new() } else { self.many(3, Self::call) };
        let stop = match self.rng.below(16) {
            0 => Stop::MaxTokens,
            1 => Stop::Pause,
            2 => Stop::Refusal,
            3 => Stop::Unusable,
            _ => Stop::Usual,
        };
        Reply { wait: self.time(), deltas: self.rng.below(4) as u8, calls, stop }
    }

    fn call(&mut self) -> Call {
        let tool = match self.rng.below(12) {
            0 => ToolName::Missing,
            1 | 2 => ToolName::Finish,
            _ => ToolName::Act,
        };
        Call { tool, acts: self.many(3, Self::tool_act), recovers: self.rng.one_in(2) }
    }

    fn to(&mut self) -> To {
        match self.rng.below(8) {
            0 => To::Parent,
            1 => To::Me,
            2 | 3 => To::Clients,
            _ => To::Agent(self.rng.below(self.agents)),
        }
    }

    fn note(&mut self) -> Note {
        match self.rng.below(20) {
            0 if self.rng.one_in(2) => Note::TooDeep,
            0 => Note::Call,
            1..=8 => Note::Text,
            _ => Note::None,
        }
    }

    fn a_move(&mut self) -> Move {
        match self.rng.below(27) {
            0..=6 => Move::Step,
            7 | 8 => Move::StepFor(self.time()),
            9 => Move::CallThenDispatch(self.time()),
            10 if self.rng.one_in(2) => Move::CallThenDispatch(self.time()),
            10 => Move::CallSampleDispatch,
            11 => Move::Sample(1 + self.rng.below(2)),
            12 => Move::StepAndWatch(self.time()),
            13 if self.rng.one_in(3) => Move::Discard(self.time()),
            13..=15 => Move::Receive(self.time()),
            16 | 17 => Move::PushUser,
            18 if self.rng.one_in(4) => Move::PushOrphanResult,
            19 if self.rng.one_in(4) => Move::PushEmptyResults,
            20 if self.rng.one_in(3) => Move::CompactAndWatch(self.time()),
            20 => Move::Compact,
            21 if self.rng.one_in(3) => Move::WaitThroughCx(self.time()),
            21 => Move::IgnoreInterrupts,
            23 if self.rng.one_in(2) => Move::Do(Act::Record),
            22 if self.rng.one_in(6) => Move::Panic,
            22 if self.rng.one_in(6) => Move::PushTooDeep,
            24 => Move::AppendReply(self.reply()),
            25 => Move::TryReceive(1 + self.rng.below(2)),
            // Beside whatever the policy does next.
            26 => {
                let mut acts = self.many(1, |g| Act::Wait(g.time()));
                acts.extend((0..1 + self.rng.below(3)).map(|_| Act::AwaitDelivery(5_000)));
                Move::Do(Act::Background(acts))
            }
            _ => Move::Do(self.tool_act()),
        }
    }

    fn spawn(&mut self, lifetime: Lifetime) -> Act {
        Act::Spawn {
            agent: self.rng.below(self.agents),
            lifetime,
            give_up: self.maybe(8, Self::time),
            join: self.maybe(2, Self::time),
            reserve: self.rng.one_in(6),
        }
    }

    /// An act of code that holds an agent's `Cx`.
    fn tool_act(&mut self) -> Act {
        if self.parks && self.depth < 2 && self.rng.one_in(5) {
            self.depth += 1;
            let acts = self.many(2, Self::tool_act);
            self.depth -= 1;
            return Act::Park { acts, give_up: self.maybe(4, Self::time) };
        }
        match self.rng.below(33) {
            0..=6 => Act::Wait(self.time()),
            7 | 8 => Act::Record,
            9 => Act::Emit,
            10..=12 => Act::Send(self.to()),
            13..=15 => Act::Request { to: self.to(), wait: self.maybe(2, Self::time) },
            16 => Act::Interrupt { to: self.to(), note: self.note() },
            17 => Act::Cancel(self.to()),
            18 => Act::CloseInbox(self.to()),
            19..=23 => {
                let lifetimes = [Lifetime::Call, Lifetime::Agent, Lifetime::Detached];
                let lifetime = *self.rng.pick(&lifetimes);
                self.spawn(lifetime)
            }
            24 => Act::HoldToken,
            25 | 26 if self.depth < 2 => {
                self.depth += 1;
                let acts = self.many(3, Self::tool_act);
                self.depth -= 1;
                if self.rng.one_in(2) { Act::Invoke(acts) } else { Act::Background(acts) }
            }
            27 => Act::Fail,
            28 => Act::Panic,
            29 => self.interrupt_delivery(),
            30 => Act::AwaitDelivery(self.time()),
            31 => Act::Sleep(self.time()),
            32 if self.rng.one_in(4) => Act::RecordTooDeep,
            // Refused, as the agent does not let its calls park.
            32 if self.rng.one_in(4) => Act::Park { acts: Vec::new(), give_up: None },
            _ => Act::Wait(self.time()),
        }
    }

    fn interrupt_delivery(&mut self) -> Act {
        let to = To::Agent(self.rng.below(self.agents));
        Act::InterruptDelivery { to, back: self.rng.below(3), note: self.note() }
    }

    /// Several things done to one agent at the same moment.
    fn burst(&mut self) -> Vec<Act> {
        let to = To::Agent(self.rng.below(self.agents));
        let mut acts = vec![Act::Wait(self.time())];
        for _ in 0..2 + self.rng.below(3) {
            acts.push(match self.rng.below(9) {
                8 => Act::InterruptDelivery { to, back: self.rng.below(2), note: self.note() },
                0..=2 => Act::Send(to),
                3 => Act::Request { to, wait: Some(self.time()) },
                4 | 5 => Act::Interrupt { to, note: self.note() },
                6 => Act::Cancel(to),
                _ => Act::CloseInbox(to),
            });
        }
        acts
    }

    fn client_act(&mut self) -> Act {
        let agent = self.rng.below(self.agents);
        match self.rng.below(42) {
            40 | 41 => self.interrupt_delivery(),
            0..=9 => Act::Wait(self.time()),
            10..=13 => self.spawn(Lifetime::Detached),
            14..=16 => Act::Send(To::Agent(agent)),
            17..=20 => Act::Request { to: To::Agent(agent), wait: self.maybe(2, Self::time) },
            21..=24 => Act::Interrupt { to: To::Agent(agent), note: self.note() },
            25..=27 => Act::Cancel(To::Agent(agent)),
            28 | 29 => Act::CloseInbox(To::Agent(agent)),
            30 | 31 => Act::Join { agent, wait: 5_000 },
            32..=35 => Act::Resume {
                agent,
                give_up: self.maybe(6, Self::time),
                instructions: self.maybe(3, |g| g.rng.below(3) as u8),
                prompt: self.rng.one_in(2),
                elsewhere: self.rng.one_in(8),
            },
            36 => Act::Abandon { agent },
            37 | 38 => Act::Shutdown,
            _ => Act::DropHarness,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seeds_plan_is_valid_and_survives_its_json() {
        for seed in 0..300 {
            let plan = Plan::generate(seed);
            assert!(plan.is_valid(), "seed {seed}");
            let read: Plan = serde_json::from_str(&plan.to_json()).expect("a plan's JSON is one");
            assert_eq!(read, plan, "seed {seed}");
        }
    }
}
