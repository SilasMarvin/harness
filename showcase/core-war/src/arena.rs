//! The game state: every agent of the round as the referee sees it, the score, and the log.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Event;
use harness_core::Events;
use harness_core::Provider;
use harness_core::Role;
use harness_middleware::Budget;
use tokio::task::JoinHandle;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Team {
    Red,
    Blue,
}

impl Team {
    pub fn name(self) -> &'static str {
        match self {
            Team::Red => "red",
            Team::Blue => "blue",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Commander,
    /// Belongs to its parent and dies with it.
    Attached,
    /// Runs under the runtime: survives its parent.
    Detached,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Death {
    Cancelled {
        by: String,
    },
    /// An ancestor it was attached to was cancelled.
    Collapsed {
        with: String,
    },
    ParentFinished {
        parent: String,
    },
    OldAge,
    Bell,
    Failed(String),
}

impl std::fmt::Display for Death {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Death::Cancelled { by } => write!(f, "cancelled by {by}"),
            Death::Collapsed { with } => write!(f, "collapsed with {with}"),
            Death::ParentFinished { parent } => write!(f, "died with its parent {parent}"),
            Death::OldAge => write!(f, "died of old age"),
            Death::Bell => write!(f, "bell"),
            Death::Failed(error) => write!(f, "failed: {error}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    Idle,
    /// A model call is in flight.
    Thinking,
    Charging {
        target: String,
    },
}

#[derive(Clone, Debug)]
pub struct Node {
    pub id: AgentId,
    pub name: String,
    pub team: Team,
    pub kind: Kind,
    pub parent: Option<AgentId>,
    pub born: Instant,
    pub activity: Activity,
    pub died: Option<(Instant, Death)>,
    /// The last line of its latest reply.
    pub said: String,
}

impl Node {
    pub fn new(id: AgentId, name: String, team: Team, kind: Kind, parent: Option<AgentId>) -> Self {
        let (born, activity, said) = (Instant::now(), Activity::Idle, String::new());
        Self { id, name, team, kind, parent, born, activity, died: None, said }
    }

    pub fn alive(&self) -> bool {
        self.died.is_none()
    }

    pub fn troop(&self) -> bool {
        self.kind != Kind::Commander
    }
}

/// The match settings.
#[derive(Clone, Debug)]
pub struct Rules {
    pub rounds: u32,
    pub round: Duration,
    pub max_live_agents: usize,
    pub max_depth: u32,
    pub max_total_tokens: u64,
    /// How long a troop lives before the referee closes its inbox.
    pub ttl: Duration,
    /// How long a Blue cancel takes to fire.
    pub charge: Duration,
    /// Live children an agent may have.
    pub fan_out: usize,
    pub spawn_cost: i64,
    pub detached_cost: i64,
    pub kill_points: i64,
    /// Red scores a point per live troop this often.
    pub hold_every: Duration,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            rounds: 2,
            round: Duration::from_secs(60),
            max_live_agents: 12,
            max_depth: 4,
            max_total_tokens: 400_000,
            ttl: Duration::from_secs(30),
            charge: Duration::from_secs(3),
            fan_out: 3,
            spawn_cost: 1,
            detached_cost: 3,
            kill_points: 5,
            hold_every: Duration::from_secs(5),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Score {
    pub red: i64,
    pub blue: i64,
}

/// The referee's record of the match, shared with the tools and the rules.
pub struct Arena {
    pub rules: Rules,
    pub budget: Arc<Budget>,
    pub(crate) troops: Arc<dyn Provider>,
    state: Mutex<State>,
}

#[derive(Clone, Default)]
pub struct State {
    pub round: u32,
    pub started: Option<Instant>,
    /// The round is over: later deaths are the bell's.
    pub bell: bool,
    pub nodes: Vec<Node>,
    pub spawned: [u32; 2],
    /// Agents a cancel targeted, and who cancelled them.
    pub kills: HashMap<AgentId, String>,
    pub total: Score,
    pub round_score: Score,
    pub log: Vec<String>,
}

impl State {
    pub fn elapsed(&self) -> Duration {
        self.started.map_or(Duration::ZERO, |started| started.elapsed())
    }

    pub fn node(&self, id: AgentId) -> Option<&Node> {
        self.nodes.iter().find(|node| node.id == id)
    }

    pub fn node_mut(&mut self, id: AgentId) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|node| node.id == id)
    }

    /// The live agent called `name`.
    pub fn find(&self, name: &str) -> Option<&Node> {
        self.live().find(|node| node.name == name)
    }

    pub fn live(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(|node| node.alive())
    }

    pub fn log(&mut self, line: impl Into<String>) {
        self.log.push(format!("{:>3}s  {}", self.elapsed().as_secs(), line.into()));
    }

    pub fn add(&mut self, team: Team, points: i64) {
        for score in [&mut self.total, &mut self.round_score] {
            match team {
                Team::Red => score.red += points,
                Team::Blue => score.blue += points,
            }
        }
    }

    /// A fresh troop name for `team`, unique in the match.
    pub(crate) fn name_for(&mut self, team: Team) -> String {
        self.spawned[team as usize] += 1;
        format!("{}-{}", team.name(), self.spawned[team as usize])
    }

    pub(crate) fn new_round(&mut self) {
        self.round += 1;
        self.started = Some(Instant::now());
        self.bell = false;
        self.nodes.clear();
        self.kills.clear();
        self.round_score = Score::default();
        self.log(format!("── round {} ──", self.round));
    }

    /// The nearest ancestor `node` was attached to that a cancel targeted.
    fn killed_ancestor<'a>(&'a self, mut node: &'a Node) -> Option<String> {
        while node.kind == Kind::Attached {
            node = self.node(node.parent?)?;
            if self.kills.contains_key(&node.id) {
                return Some(node.name.clone());
            }
        }
        None
    }

    fn finish(
        &mut self,
        id: AgentId,
        cause: Option<CancelCause>,
        error: Option<&String>,
        points: i64,
    ) {
        let Some(node) = self.node(id).filter(|node| node.alive()) else { return };
        let death = match cause {
            _ if self.bell => Death::Bell,
            Some(CancelCause::ShutDown) => Death::Bell,
            Some(CancelCause::Cancelled) => match (self.kills.get(&id), self.killed_ancestor(node))
            {
                (Some(by), _) => Death::Cancelled { by: by.clone() },
                (None, Some(with)) => Death::Collapsed { with },
                (None, None) => Death::Cancelled { by: "?".into() },
            },
            Some(CancelCause::ParentFinished) => {
                let parent = node.parent.and_then(|parent| self.node(parent));
                Death::ParentFinished { parent: parent.map_or("?".into(), |p| p.name.clone()) }
            }
            None => match error {
                Some(error) => Death::Failed(error.lines().next().unwrap_or_default().into()),
                None => Death::OldAge,
            },
        };
        let (name, red_troop) = (node.name.clone(), node.team == Team::Red && node.troop());
        let node = self.node_mut(id).expect("found above");
        node.died = Some((Instant::now(), death.clone()));
        node.activity = Activity::Idle;
        match death {
            Death::Bell => return,
            Death::OldAge => self.log(format!("⌛ {name} {death}")),
            _ => self.log(format!("✝ {name} {death}")),
        }
        if red_troop && matches!(death, Death::Cancelled { .. } | Death::Collapsed { .. }) {
            self.add(Team::Blue, points);
        }
    }

    /// The process trees, one line per agent with its team and whether it is alive. The
    /// audience also sees the dead for `linger` and the commanders' last words.
    pub fn tree(&self, ttl: Duration, linger: Duration) -> Vec<(Team, bool, String)> {
        let mut lines = Vec::new();
        for root in self.nodes.iter().filter(|n| n.parent.is_none()) {
            self.branch(root, String::new(), "", ttl, linger, &mut lines);
        }
        lines
    }

    fn shown(&self, node: &Node, linger: Duration) -> bool {
        match &node.died {
            None => true,
            Some((when, _)) if when.elapsed() < linger => true,
            Some(_) => {
                self.nodes.iter().any(|n| n.parent == Some(node.id) && self.shown(n, linger))
            }
        }
    }

    fn branch(
        &self,
        node: &Node,
        lead: String,
        branch: &str,
        ttl: Duration,
        linger: Duration,
        lines: &mut Vec<(Team, bool, String)>,
    ) {
        let mark = match (&node.died, node.kind) {
            (Some((_, Death::OldAge)), _) => "⌛",
            (Some(_), _) => "✝",
            (None, Kind::Detached) => "◇",
            (None, _) => "●",
        };
        let status = match (&node.died, &node.activity) {
            (Some((_, death)), _) => death.to_string(),
            (None, Activity::Idle) => "idle".into(),
            (None, Activity::Thinking) => "thinking".into(),
            (None, Activity::Charging { target }) => format!("⚡ charging cancel of {target}"),
        };
        let extra = match node.kind {
            _ if !node.alive() => String::new(),
            Kind::Commander if linger.is_zero() || node.said.is_empty() => String::new(),
            Kind::Commander => {
                let said: String = node.said.chars().take(70).collect();
                format!("  “{said}{}”", if said.len() < node.said.len() { "…" } else { "" })
            }
            _ => format!("  {}s left", ttl.saturating_sub(node.born.elapsed()).as_secs()),
        };
        let line = format!("{lead}{branch}{mark} {} {status}{extra}", node.name);
        lines.push((node.team, node.alive(), line));
        let children: Vec<&Node> = self
            .nodes
            .iter()
            .filter(|n| n.parent == Some(node.id) && self.shown(n, linger))
            .collect();
        let lead = match branch {
            "├─" => format!("{lead}│ "),
            "└─" => format!("{lead}  "),
            _ => lead,
        };
        for (i, child) in children.iter().enumerate() {
            let branch = if i + 1 == children.len() { "└─" } else { "├─" };
            self.branch(child, lead.clone(), branch, ttl, linger, lines);
        }
    }
}

impl Arena {
    pub fn new(rules: Rules, troops: Arc<dyn Provider>) -> Arc<Self> {
        let budget = Budget::new()
            .max_live_agents(rules.max_live_agents)
            .max_depth(rules.max_depth)
            .max_total_tokens(rules.max_total_tokens, 0);
        Arc::new(Self { rules, budget: Arc::new(budget), troops, state: Mutex::default() })
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What `ps` shows the agents: the clock, the score, and the live process trees.
    pub fn ps(&self) -> String {
        let state = self.state();
        let rules = &self.rules;
        let mut out = format!(
            "t={}s of {}s, {} of {} agents live, score red {} blue {}. ● attached, ◇ detached, \
             ✝ dead (shown while a descendant lives).\n",
            state.elapsed().as_secs(),
            rules.round.as_secs(),
            state.live().count(),
            rules.max_live_agents,
            state.total.red,
            state.total.blue,
        );
        for (team, _, line) in state.tree(rules.ttl, Duration::ZERO) {
            out.push_str(&format!("[{}] {line}\n", team.name()));
        }
        out
    }

    /// Keep the record in step with the runtime's events until the subscription ends.
    pub(crate) fn watch(self: Arc<Self>, mut events: Events) -> JoinHandle<()> {
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                self.observe(&event);
            }
        })
    }

    fn observe(&self, event: &Event) {
        let mut state = self.state();
        let Some(id) = event.agent() else { return };
        if let Event::AgentFinished(e) = event {
            return state.finish(id, e.cancel_cause, e.error.as_ref(), self.rules.kill_points);
        }
        let Some(node) = state.node_mut(id) else { return };
        let charging = matches!(node.activity, Activity::Charging { .. });
        match event {
            Event::ModelCallStarted(_) if !charging => node.activity = Activity::Thinking,
            Event::ModelCallCompleted(_) | Event::ModelCallFailed(_) if !charging => {
                node.activity = Activity::Idle;
            }
            Event::MessageAppended(e) if e.message.role == Role::Assistant => {
                let text = e.message.text();
                if let Some(line) = text.lines().rfind(|line| !line.trim().is_empty()) {
                    node.said = line.trim().to_string();
                }
            }
            _ => {}
        }
    }
}
