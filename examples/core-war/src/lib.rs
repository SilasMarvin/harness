//! Core War on an agent runtime: two teams of agents whose tools are runtime operations (spawn,
//! ps, cancel, interrupt, whisper), the rules as tool middleware, and a [`Referee`] that runs
//! timed rounds on one [`Harness`] under a live-agent cap and a token budget.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use harness_core::AgentId;
use harness_core::Endpoint;
use harness_core::Harness;
use harness_core::NoopJournal;
use harness_core::Provider;
use harness_core::text_content;
use harness_middleware::Retry;
use tokio::task::JoinHandle;
use tokio::time::Instant;

pub mod arena;
pub mod rules;
pub mod tools;

pub use arena::Arena;
pub use arena::Rules;
pub use arena::Score;
pub use arena::Team;

use crate::arena::Kind;
use crate::arena::Node;

const SITREP_GAP: Duration = Duration::from_millis(1500);
const BELL_GRACE: Duration = Duration::from_secs(10);
const RETRY_WAIT: Duration = Duration::from_secs(1);

/// Runs the match: deploys both commanders each round, feeds them situation reports, retires
/// troops past their lifetime, scores, and clears the board at the bell.
pub struct Referee {
    pub harness: Harness,
    pub arena: Arc<Arena>,
    commanders: Arc<dyn Provider>,
    endpoint: Endpoint,
    watcher: JoinHandle<()>,
}

impl Referee {
    pub fn new(rules: Rules, commanders: Arc<dyn Provider>, troops: Arc<dyn Provider>) -> Self {
        let arena = Arena::new(rules, troops);
        let retry = Retry::new(NonZeroU32::new(3).expect("nonzero"), RETRY_WAIT, 4 * RETRY_WAIT);
        let harness = Harness::builder(Arc::new(NoopJournal))
            .layer_spawn(arena.budget.clone())
            .layer_model(Arc::new(retry))
            .layer_model(arena.budget.clone())
            .layer_tool(Arc::new(rules::RuleBook(arena.clone())))
            .build();
        let capacity = NonZeroUsize::new(1 << 16).expect("nonzero");
        let watcher = arena.clone().watch(harness.subscribe(capacity));
        let endpoint = harness.endpoint();
        Self { harness, arena, commanders, endpoint, watcher }
    }

    /// Start a round: a fresh board with both commanders on it.
    pub async fn deploy(&self) -> anyhow::Result<()> {
        self.arena.state().new_round();
        for team in [Team::Red, Team::Blue] {
            let mailbox = self.harness.mailbox();
            let agent = tools::commander(&self.arena, self.commanders.clone(), team);
            let name = format!("{}-cmd", team.name());
            let node = Node::new(mailbox.id(), name, team, Kind::Commander, None);
            self.arena.state().nodes.push(node);
            self.harness.spawn(agent).inbox(&mailbox).execute().await?;
        }
        Ok(())
    }

    /// Send `team`'s commander a situation report and wait up to `timeout` for its answer.
    pub async fn sitrep(&self, team: Team, timeout: Duration) -> anyhow::Result<String> {
        let commander = {
            let state = self.arena.state();
            let mut commanders = state.live().filter(|n| n.kind == Kind::Commander);
            commanders.find(|n| n.team == team).map(|n| n.id).context("no commander")?
        };
        let report = format!("Situation report.\n{}", self.arena.ps());
        let reply = self.endpoint.request(commander, text_content(report), timeout).await?;
        Ok(reply.text())
    }

    /// Make troops past their lifetime finish: their inbox closes, and each call interrupts what
    /// they are doing, so they end once their queued deliveries are drained.
    pub fn retire(&self) {
        let ttl = self.arena.rules.ttl;
        let expired: Vec<AgentId> = {
            let state = self.arena.state();
            let expired = state.live().filter(|n| n.troop() && n.born.elapsed() >= ttl);
            expired.map(|n| n.id).collect()
        };
        for id in expired {
            let _ = self.endpoint.close(id);
            let _ = self.endpoint.interrupt(id, None);
        }
    }

    /// End the round: cancel every agent still live and wait for them to finish. Returns the
    /// round's score.
    pub async fn bell(&self) -> Score {
        let live: Vec<AgentId> = {
            let mut state = self.arena.state();
            state.bell = true;
            state.live().map(|n| n.id).collect()
        };
        for id in live {
            let _ = self.endpoint.cancel(id);
        }
        let deadline = Instant::now() + BELL_GRACE;
        while self.arena.state().live().next().is_some() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.arena.state().round_score
    }

    /// Play one round on the clock.
    pub async fn play_round(&self) -> anyhow::Result<Score> {
        self.deploy().await?;
        let rules = &self.arena.rules;
        let deadline = Instant::now() + rules.round;
        let command = |team: Team| async move {
            while Instant::now() < deadline {
                let report = self.sitrep(team, deadline - Instant::now()).await;
                if let Err(e) = report
                    && Instant::now() < deadline
                {
                    let error = format!("{e:#}");
                    let first = error.lines().next().unwrap_or_default();
                    self.arena.state().log(format!("✗ {}-cmd: {first}", team.name()));
                }
                tokio::time::sleep(SITREP_GAP).await;
            }
        };
        let clock = async {
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            let mut hold = Instant::now() + rules.hold_every;
            while Instant::now() < deadline {
                tick.tick().await;
                self.retire();
                if Instant::now() >= hold {
                    let mut state = self.arena.state();
                    let held = state.live().filter(|n| n.team == Team::Red && n.troop()).count();
                    state.add(Team::Red, held as i64);
                    hold += rules.hold_every;
                }
            }
        };
        tokio::select! {
            _ = clock => {}
            _ = async { tokio::join!(command(Team::Red), command(Team::Blue)) } => {}
        }
        Ok(self.bell().await)
    }

    pub async fn shutdown(self) {
        self.harness.shutdown().await;
        let _ = self.watcher.await;
    }
}
