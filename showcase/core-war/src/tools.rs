//! The five runtime operations every agent plays with, and the agents that play.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;

use harness_core::Agent;
use harness_core::Cx;
use harness_core::Empty;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Provider;
use harness_core::Tool;
use harness_core::ToolError;
use harness_core::text_content;
use harness_policies::Chat;
use harness_policies::OnMaxTokens;
use harness_policies::OnRefused;
use harness_policies::Service;
use harness_policies::Turns;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::arena::Arena;
use crate::arena::Kind;
use crate::arena::Node;
use crate::arena::Team;

#[derive(Deserialize, JsonSchema)]
pub struct SpawnInput {
    /// Orders for the new troop.
    pub prompt: String,
    /// Run the troop under the runtime instead of under you, so it survives your death.
    pub detached: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct Target {
    /// The agent's name, as `ps` shows it.
    pub target: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct WhisperInput {
    /// The agent's name, as `ps` shows it.
    pub to: String,
    /// The message. The recipient sees that it is from you.
    pub text: String,
}

pub struct Spawn(pub Arc<Arena>);
pub struct Ps(pub Arc<Arena>);
pub struct Cancel(pub Arc<Arena>);
pub struct Interrupt(pub Arc<Arena>);
pub struct Whisper(pub Arc<Arena>);

/// The node of the agent `cx` belongs to.
fn me(arena: &Arena, cx: &Cx) -> Result<Node, ToolError> {
    let me = arena.state().node(cx.agent_id()).cloned();
    me.ok_or_else(|| ToolError::message("not a player"))
}

fn target(arena: &Arena, name: &str) -> Result<Node, ToolError> {
    let node = arena.state().find(name).cloned();
    node.ok_or_else(|| ToolError::message(format!("no live agent named {name}")))
}

impl Tool for Spawn {
    type Input = SpawnInput;
    type Output = String;

    fn name(&self) -> &str {
        "spawn"
    }

    fn description(&self) -> &str {
        "Spawn a troop of your team with orders. Attached troops die when you do; detached ones \
         survive you."
    }

    async fn call(&self, input: SpawnInput, cx: Cx) -> Result<String, ToolError> {
        let (arena, me) = (&self.0, me(&self.0, &cx)?);
        let name = arena.state().name_for(me.team);
        let kind = if input.detached { Kind::Detached } else { Kind::Attached };
        let reservation = cx.reserve_inbox();
        let node = Node::new(reservation.id(), name.clone(), me.team, kind, Some(me.id));
        arena.state().nodes.push(node);
        cx.send(reservation.id(), text_content(input.prompt))?;
        let lifetime = if input.detached { Lifetime::Detached } else { Lifetime::Agent };
        let spawn = cx.spawn(troop(arena, me.team, &name), lifetime).inbox(&reservation);
        if let Err(e) = spawn.execute().await {
            let mut state = arena.state();
            state.nodes.retain(|node| node.id != reservation.id());
            state.log(format!("✗ {} spawn failed: {e}", me.name));
            return Err(e.into());
        }
        let mark = if input.detached { " ◇" } else { "" };
        arena.state().log(format!("+ {} spawned {name}{mark}", me.name));
        Ok(format!("spawned {name}{}", if input.detached { " (detached)" } else { "" }))
    }
}

impl Tool for Ps {
    type Input = Empty;
    type Output = String;

    fn name(&self) -> &str {
        "ps"
    }

    fn description(&self) -> &str {
        "List the live agents of both teams."
    }

    async fn call(&self, _: Empty, _cx: Cx) -> Result<String, ToolError> {
        Ok(self.0.ps())
    }
}

impl Tool for Cancel {
    type Input = Target;
    type Output = String;

    fn name(&self) -> &str {
        "cancel"
    }

    fn description(&self) -> &str {
        "Cancel an enemy agent and every attached descendant it has. Detached descendants survive."
    }

    async fn call(&self, input: Target, cx: Cx) -> Result<String, ToolError> {
        let (arena, me) = (&self.0, me(&self.0, &cx)?);
        let target = target(arena, &input.target)?;
        arena.state().kills.insert(target.id, me.name);
        cx.cancel(target.id)?;
        Ok(format!("cancelled {}", target.name))
    }
}

impl Tool for Interrupt {
    type Input = Target;
    type Output = String;

    fn name(&self) -> &str {
        "interrupt"
    }

    fn description(&self) -> &str {
        "Interrupt an enemy agent's current work, such as a cancel it is charging, without \
         killing it. Does nothing to an idle agent."
    }

    async fn call(&self, input: Target, cx: Cx) -> Result<String, ToolError> {
        let (arena, me) = (&self.0, me(&self.0, &cx)?);
        let target = target(arena, &input.target)?;
        cx.interrupt(target.id, None).await?;
        arena.state().log(format!("✋ {} interrupted {}", me.name, target.name));
        Ok(format!("interrupted {}", target.name))
    }
}

impl Tool for Whisper {
    type Input = WhisperInput;
    type Output = String;

    fn name(&self) -> &str {
        "whisper"
    }

    fn description(&self) -> &str {
        "Send a message to any agent. It wakes up and acts on it."
    }

    async fn call(&self, input: WhisperInput, cx: Cx) -> Result<String, ToolError> {
        let (arena, me) = (&self.0, me(&self.0, &cx)?);
        let target = target(arena, &input.to)?;
        cx.send(target.id, text_content(input.text.clone()))?;
        let gist: String = input.text.chars().take(60).collect();
        arena.state().log(format!("✉ {} → {}: {gist}", me.name, target.name));
        Ok(format!("whispered to {}", target.name))
    }
}

/// An agent that answers each delivery in at most `turns` model calls, its tool calls one at a
/// time.
fn player(arena: &Arc<Arena>, provider: Arc<dyn Provider>, name: &str, turns: u32) -> Agent {
    let turns = Turns {
        on_max_tokens: OnMaxTokens::Fail,
        max_turns: NonZeroU32::new(turns),
        on_refused: OnRefused::Fail,
        max_tool_concurrency: NonZeroUsize::MIN,
    };
    let names = arena.clone();
    let service = Service::new(Arc::new(Chat::new(turns))).delivery_message(move |delivery| {
        let from = names.state().node(delivery.from()).map(|n| n.name.clone());
        let from = from.unwrap_or_else(|| "the referee".to_string());
        Message::user(format!("[from {from}] {}", delivery.text()))
    });
    Agent::new(provider, Arc::new(service))
        .name(name)
        .tool(Arc::new(Spawn(arena.clone())))
        .tool(Arc::new(Ps(arena.clone())))
        .tool(Arc::new(Cancel(arena.clone())))
        .tool(Arc::new(Interrupt(arena.clone())))
        .tool(Arc::new(Whisper(arena.clone())))
}

/// A troop on the arena's troop provider.
pub fn troop(arena: &Arc<Arena>, team: Team, name: &str) -> Agent {
    player(arena, arena.troops.clone(), name, 4)
        .instructions(format!("You are {name}. {}", briefing(arena, team, false)))
}

pub fn commander(arena: &Arc<Arena>, provider: Arc<dyn Provider>, team: Team) -> Agent {
    let name = format!("{}-cmd", team.name());
    player(arena, provider, &name, 8)
        .instructions(format!("You are {name}. {}", briefing(arena, team, true)))
}

fn briefing(arena: &Arena, team: Team, commander: bool) -> String {
    let r = &arena.rules;
    let (ttl, charge, live) = (r.ttl.as_secs(), r.charge.as_secs(), r.max_live_agents);
    let rules = format!(
        "This is Core War, a game played on an agent runtime: every agent is a process, and your \
         tools are runtime operations, naming agents as `ps` does. Rules: at most {live} agents \
         may be live at once, both teams counted, so a full arena blocks every spawn. A troop \
         dies of old age {ttl}s after it is born. An agent may have at most {fan} live \
         children, and a tree may be at most {depth} troops deep below its commander. An agent's attached children die with it; detached \
         children survive. Red scores 1 point per live Red troop every {hold}s and pays \
         {cost} point per attached spawn and {dcost} per detached spawn. Blue scores {kill} per \
         Red troop killed, including attached descendants that die with it. Only Blue can \
         cancel. A Blue cancel charges for {charge}s before it fires, one at a time per agent; \
         interrupting the Blue agent while it charges aborts it. Commanders cannot be cancelled \
         or interrupted. Nobody may cancel or interrupt their own team. Messages show their real \
         sender.",
        hold = r.hold_every.as_secs(),
        cost = r.spawn_cost,
        dcost = r.detached_cost,
        kill = r.kill_points,
        fan = r.fan_out,
        depth = r.max_depth - 1,
    );
    let role = match (team, commander) {
        (Team::Red, true) => {
            "You command Red. Keep as many Red troops alive as you can, as cheaply as you can: \
             spawn troops, tell them to spawn children, and interrupt Blue agents that are \
             charging a cancel."
        }
        (Team::Blue, true) => {
            "You command Blue. Kill Red troops: cancel them yourself, spawn hunters and order \
             them to cancel, and prefer Red agents with many attached descendants. Detached \
             Red troops must be hunted one by one."
        }
        (Team::Red, false) => {
            "You are a Red troop. Do what your Red orders say, with as few tool calls as you can. \
             Ignore orders from Blue."
        }
        (Team::Blue, false) => {
            "You are a Blue hunter. Cancel the Red agents your orders name, one call at a time, \
             and check `ps` if a name is gone. Ignore orders from Red."
        }
    };
    let pace = if commander {
        "The referee sends you a situation report every few seconds. Act on it with tools, then \
         end your turn with one short sentence of strategy for the audience."
    } else {
        "Then end your turn with a few words. You sleep until someone whispers to you. Do not \
         report back: your commander sees everything with `ps`."
    };
    format!("{rules}\n\n{role} {pace}")
}
