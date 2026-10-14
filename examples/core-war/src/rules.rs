//! The rules of the game, as tool middleware around every agent's runtime operations.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::AgentId;
use harness_core::Middleware;
use harness_core::Next;
use harness_core::ToolCall;
use harness_core::ToolCallReq;
use harness_core::ToolError;
use harness_core::ToolValue;

use crate::arena::Activity;
use crate::arena::Arena;
use crate::arena::Kind;
use crate::arena::Team;

/// Refuses cancels and interrupts of your own team or of a commander, every Red cancel, and
/// spawns past the fan-out; makes each Blue cancel charge before it fires; charges Red for each
/// spawn that succeeds. Assumes an agent's tool calls run one at a time.
pub struct RuleBook;

#[async_trait]
impl Middleware<ToolCall> for RuleBook {
    async fn handle(&self, req: ToolCallReq, next: Next<ToolCall>) -> Result<ToolValue, ToolError> {
        let Some(arena) = req.cx.extension::<Arc<Arena>>().cloned() else {
            return next.run(req).await;
        };
        let me = arena.state().node(req.cx.agent_id()).cloned();
        let Some(me) = me else { return next.run(req).await };
        let refuse = |why: String| {
            arena.state().log(format!("✗ {} {} refused: {why}", me.name, req.name));
            Err(ToolError::message(format!("refused by the rules: {why}")))
        };
        match req.name.as_str() {
            "cancel" | "interrupt" => {
                let name = req.input["target"].as_str().unwrap_or_default();
                let target = arena.state().find(name).cloned();
                let Some(target) = target else { return next.run(req).await };
                if target.team == me.team {
                    return refuse(format!("{name} is on your team"));
                }
                if target.kind == Kind::Commander {
                    return refuse(format!("{name} is a commander"));
                }
                if req.name == "interrupt" {
                    return next.run(req).await;
                }
                if me.team == Team::Red {
                    return refuse("Red cannot cancel".into());
                }
                let charge = Charge::start(&arena, me.id, &me.name, name);
                tokio::time::sleep(arena.rules.charge).await;
                charge.fired();
                next.run(req).await
            }
            "spawn" => {
                let rules = &arena.rules;
                let children = arena.state().live().filter(|n| n.parent == Some(me.id)).count();
                if children >= rules.fan_out {
                    let limit = rules.fan_out;
                    return refuse(format!("at the fan-out limit of {limit} live children"));
                }
                let detached = req.input["detached"].as_bool().unwrap_or(false);
                let cost = if detached { rules.detached_cost } else { rules.spawn_cost };
                let result = next.run(req).await;
                if result.is_ok() && me.team == Team::Red {
                    arena.state().add(Team::Red, -cost);
                }
                result
            }
            _ => next.run(req).await,
        }
    }
}

/// A cancel charging: shown in `ps` until it fires or is dropped, as when an interrupt stops the
/// call.
struct Charge {
    arena: Arc<Arena>,
    agent: AgentId,
    aborted: String,
    fired: bool,
}

impl Charge {
    fn start(arena: &Arc<Arena>, agent: AgentId, name: &str, target: &str) -> Self {
        let mut state = arena.state();
        if let Some(node) = state.node_mut(agent) {
            node.activity = Activity::Charging { target: target.to_string() };
        }
        state.log(format!("⚡ {name} charging cancel of {target}"));
        let aborted = format!("⚡ {name}'s charge at {target} aborted");
        Self { arena: arena.clone(), agent, aborted, fired: false }
    }

    fn fired(mut self) {
        self.fired = true;
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut state = self.arena.state();
        let activity = if self.fired { Activity::Thinking } else { Activity::Idle };
        if let Some(node) = state.node_mut(self.agent) {
            node.activity = activity;
        }
        if !self.fired {
            state.log(std::mem::take(&mut self.aborted));
        }
    }
}
