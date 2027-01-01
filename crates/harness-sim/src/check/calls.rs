//! What tool calls and model calls are promised.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Role;
use harness_core::StopReason;
use harness_core::ToolErrorKind;
use harness_core::ToolUse;
use harness_core::render_text;
use serde_json::Value;

use super::Append;
use super::Checker;
use super::Life;
use super::is_drawn;
use super::is_elsewhere;
use super::messages::Busy;
use super::replay;
use super::texts;
use crate::plan::Fault;
use crate::plan::Io;
use crate::policy::TRY;
use crate::world::Stopping;
use crate::world::What;

/// A call of one of the simulator's tools.
pub(super) struct Tool<'a> {
    pub(super) agent: AgentId,
    pub(super) id: Option<&'a str>,
    /// Another tool, a policy or a middleware made it, rather than the model.
    pub(super) invoked: bool,
    pub(super) must_finish: bool,
    input: &'a Value,
    pub(super) begun: usize,
    pub(super) ended: Option<usize>,
    pub(super) result: Option<&'a Result<String, String>>,
    /// Its token was cancelled when it ended.
    pub(super) stopped: bool,
}

pub(super) type Tools<'a> = BTreeMap<u64, Tool<'a>>;
pub(super) type Found = Vec<(&'static str, &'static str, String)>;

/// An assistant message, whose tool uses an agent dispatches.
struct Reply<'a> {
    message: &'a Arc<Message>,
    /// Its append; `None` for one its agent started with.
    append: Option<&'a Append>,
}

impl Reply<'_> {
    fn uses(&self, id: &str) -> impl Iterator<Item = &ToolUse> {
        self.message.tool_uses().into_iter().filter(move |tool_use| tool_use.id == id)
    }
}

/// The tools an agent has.
const TOOLS: [&str; 2] = ["act", "finish"];

impl Checker<'_> {
    pub(super) fn calls(&mut self) {
        let tools = self.tool_calls();
        let mut found = Found::new();
        for life in self.sound() {
            self.dispatches(life, &tools, &mut found);
            self.results(life, &tools, &mut found);
            self.model_replies(life, &mut found);
            self.samples(life, &mut found);
            self.checkpoints(life, &mut found);
        }
        self.invocations(&tools, &mut found);
        self.stopped_calls(&tools, &mut found);
        self.must_finish(&tools, &mut found);
        self.layers_wait(&mut found);
        self.reasoning(&mut found);
        for (call, tool) in &tools {
            let returned = matches!(tool.result, Some(Ok(text) | Err(text)) if text != "panicked");
            let Some(life) = self.life_of(tool.agent, tool.begun) else { continue };
            let ended = tool.ended.unwrap_or(self.w.seen.len());
            // What the policy still runs through a `Cx` stops as it returns.
            let over =
                || self.call_over(life, ended) || life.ended.is_some_and(|over| over < ended);
            let stopped = self.may_stop(life, ended) || tool.invoked && over();
            if tool.stopped && returned && self.is_sound(life) && !stopped {
                let detail = format!(
                    "{}: nothing stopped call {call}, whose token is",
                    self.name(tool.agent)
                );
                found.push(("tool", "stopped", detail));
            }
        }
        let mut narrowed = BTreeMap::new();
        for what in self.w.seen.iter().map(|seen| &seen.what) {
            let (agent, tools) = match what {
                What::ModelCall { agent, tools, .. } => (agent, tools),
                What::Offering { agent, tools } => {
                    narrowed.insert(*agent, tools);
                    continue;
                }
                What::Session { agent, call: "build_request", .. } => {
                    narrowed.remove(agent);
                    continue;
                }
                _ => continue,
            };
            if self.shared.contains(agent) {
                continue;
            }
            let good = match narrowed.get(agent) {
                Some(narrowed) => tools == *narrowed,
                None => *tools == TOOLS,
            };
            if !good {
                let detail = format!("{} offers the model {tools:?}", self.name(*agent));
                found.push(("model", "tools", detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    pub(super) fn tool_calls(&self) -> Tools<'_> {
        let mut tools = Tools::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            match &seen.what {
                What::ToolStarted { agent, call, tool_use, invoked, must_finish, input } => {
                    let tool = Tool {
                        agent: *agent,
                        id: tool_use.as_deref(),
                        invoked: *invoked,
                        must_finish: *must_finish,
                        input,
                        begun: i,
                        ended: None,
                        result: None,
                        stopped: false,
                    };
                    tools.insert(*call, tool);
                }
                What::ToolEnded { call, result, stopped, .. } => {
                    if let Some(tool) = tools.get_mut(call) {
                        tool.ended = Some(i);
                        (tool.result, tool.stopped) = (result.as_ref(), *stopped);
                    }
                }
                _ => {}
            }
        }
        tools
    }

    /// The life of `agent` that was seen last before `at`, in the same process.
    pub(super) fn life_of(&self, agent: AgentId, at: usize) -> Option<&Life> {
        let phase = self.w.seen[at].phase;
        self.lives.iter().rfind(|life| life.agent == agent && life.phase == phase && life.from < at)
    }

    /// Whether anything, an interrupt and a failed write included, may have stopped a call of
    /// `life` before `at`.
    pub(super) fn may_stop(&self, life: &Life, at: usize) -> bool {
        // One can come as soon as the agent is being started.
        let interrupted = self.between(life.asked, at).any(|(_, what)| match what {
            What::Stopping { stop: Stopping::Interrupt(agent, ..), .. }
            | What::SessionDropped { agent, .. } => *agent == life.agent,
            _ => false,
        });
        interrupted || self.is_stopped(life, at) || life.failure.is_some_and(|failure| failure < at)
    }

    /// The assistant messages `life` had before `at`, the latest first.
    fn replies<'b>(&'b self, life: &Life, at: usize) -> impl Iterator<Item = Reply<'b>> {
        let started = life.started.map(|started| &self.w.seen[started].what);
        let first = match started {
            Some(What::PolicyStarted { state, .. }) => &state.history[..],
            _ => &[],
        };
        let is_assistant = |message: &Arc<Message>| message.role == Role::Assistant;
        let appended = self.appends_of(life).rev().filter(move |(begun, _)| *begun < at).flat_map(
            |(_, append)| {
                append.events.iter().rev().filter_map(move |event| match &**event {
                    Event::MessageAppended(m) => {
                        Some(Reply { message: &m.message, append: Some(append) })
                    }
                    _ => None,
                })
            },
        );
        appended
            .chain(first.iter().rev().map(|message| Reply { message, append: None }))
            .filter(move |reply| is_assistant(reply.message))
    }

    /// What came before reasoning that a model bound to it stays as it was. Only a policy that sent
    /// a request of a history that had changed since has a reply bound to another.
    fn reasoning(&self, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::RefusedReasoning { agent, why } = &seen.what else { continue };
            let stale = self.between(0, i).any(|(at, what)| match what {
                What::ModelCall { agent: a, messages, .. } if a == agent => {
                    texts(messages) != texts(&replay(self.records_at(*agent, at)).history)
                }
                _ => false,
            });
            if !stale && !self.shared.contains(agent) {
                let detail = format!("{} at #{i}: {why}", self.name(*agent));
                found.push(("model", "reasoning", detail));
            }
        }
    }

    /// The tools that the request `reply` answers let the model call. One that no call of this run
    /// gave may call every tool.
    fn offered(&self, life: &Life, reply: &Message) -> Vec<&str> {
        let answer = reply.text().rsplit(' ').next().and_then(|number| number.parse::<u64>().ok());
        let calls =
            self.between(life.from, life.to).filter(|_| !is_elsewhere(reply) || is_drawn(reply));
        let offered = calls.filter_map(|(_, what)| match what {
            What::ModelCall { agent, answer: a, tools, .. }
                if *agent == life.agent && Some(*a) == answer =>
            {
                Some(tools.iter().map(String::as_str).collect())
            }
            _ => None,
        });
        offered.last().unwrap_or(TOOLS.to_vec())
    }

    /// Each tool use of a reply runs once, with its input, once the reply is journaled, as many at
    /// a time as the policy says and no more, and its result is appended as soon as it is there.
    fn dispatches(&self, life: &Life, tools: &Tools<'_>, found: &mut Found) {
        let (Some(started), Some(plan)) = (life.started, self.entry(life.agent)) else { return };
        let ended = life.ended.unwrap_or(life.to);
        let ended = life.failure.map_or(ended, |failure| failure.min(ended)).max(started);
        let name = self.name(life.agent);
        let at_once = plan.tools_at_once.max(1);
        let mut runs: BTreeMap<(Option<usize>, &str), usize> = BTreeMap::new();
        let mut open = BTreeSet::new();
        // Those of a dispatch the policy dropped, which count for no later reply.
        let mut left = BTreeSet::new();
        let mut uses: Vec<&str> = Vec::new();
        let (mut begun, mut over, mut answered) = (0_usize, 0_usize, 0_usize);
        let mut busy = Busy::default();
        for (i, what) in self.between(started, ended) {
            if self.at(i) > self.at(i - 1) && busy.has_no_append() {
                let mut running = tools.values().filter(|tool| {
                    tool.agent == life.agent
                        && tool.begun < i
                        && tool.ended.is_none_or(|ended| ended >= i)
                });
                // Once its work is stopped, a call that must finish holds up the end of the others.
                let holds =
                    |tool: &Tool<'_>| tool.invoked || tool.must_finish && self.may_stop(life, i);
                let free = !running.any(holds) && !self.has_children(life, i);
                if free && over > answered + self.kept_parked(life.agent, i).len() {
                    let detail = format!("{name}: at #{i} a call has ended and has no result");
                    found.push(("tool", "held", detail));
                    return;
                }
                if free
                    && begun > 0
                    && !open.is_empty()
                    && open.len() < at_once
                    && begun < uses.len()
                {
                    let detail = format!(
                        "{name}: at #{i} {} calls run, {} wait and {at_once} may run",
                        open.len(),
                        uses.len() - begun
                    );
                    found.push(("tool", "waits", detail));
                    return;
                }
            }
            busy.see(life.agent, i, what);
            match what {
                What::SessionDropped { agent, .. } if *agent == life.agent => {
                    uses.clear();
                    left.extend(open.iter().copied());
                    (begun, over, answered) = (0, 0, 0);
                }
                What::Append { agent, events, .. } if *agent == life.agent => {
                    for event in events {
                        let Event::MessageAppended(m) = &**event else { continue };
                        if m.message.role == Role::Assistant {
                            uses = m.message.tool_uses().iter().map(|u| &*u.name).collect();
                            let offered = self.offered(life, &m.message);
                            uses.retain(|name| offered.contains(name));
                            left.extend(open.iter().copied());
                            (begun, over, answered) = (0, 0, 0);
                        }
                        let results = m.message.content.iter().filter_map(|b| b.as_tool_result());
                        answered += results
                            .filter(|r| !render_text(&r.content).starts_with("unknown tool"))
                            .count();
                    }
                }
                What::ToolEnded { call, .. } if open.remove(call) => {
                    over += usize::from(!left.remove(call));
                }
                What::ToolStarted { agent, call, invoked: false, .. } if *agent == life.agent => {
                    let tool = &tools[call];
                    let id = tool.id.unwrap_or_default();
                    // One that a dropped dispatch left parked runs again, for the run that ended.
                    let running = open.iter().any(|call: &u64| tools[call].id == tool.id);
                    let again = !running && self.kept_parked(life.agent, i).contains(id);
                    if again && over > 0 {
                        (begun, over) = (begun - 1, over - 1);
                    }
                    open.insert(*call);
                    begun += 1;
                    if open.len() > at_once {
                        let detail =
                            format!("{name}: {} calls run at #{i}, of {at_once}", open.len());
                        found.push(("tool", "too-many", detail));
                    }
                    let reply = self.replies(life, i).next();
                    let Some(reply) = reply.filter(|reply| reply.uses(id).next().is_some()) else {
                        let detail = format!("{name}: call {call} answers no tool use");
                        found.push(("tool", "unasked", detail));
                        continue;
                    };
                    let offered = reply.append.map(|_| self.offered(life, reply.message));
                    let is_offered = |tool_use: &ToolUse| {
                        offered.as_ref().is_none_or(|offered| offered.contains(&&*tool_use.name))
                    };
                    if !reply.uses(id).any(is_offered) {
                        let detail =
                            format!("{name}: call {call} runs a tool the model was not offered");
                        found.push(("tool", "unoffered", detail));
                    }
                    let append = reply.append.map(|append| append.seen);
                    let runs = runs.entry((append, id)).or_default();
                    *runs = if again { 1 } else { *runs + 1 };
                    if *runs > reply.uses(id).count() {
                        let detail = format!("{name}: call {call} runs tool use {id} again");
                        found.push(("tool", "twice", detail));
                    }
                    if !reply.uses(id).any(|tool_use| tool_use.input == *tool.input) {
                        let detail = format!("{name}: call {call} has the input {}", tool.input);
                        found.push(("tool", "input", detail));
                    }
                    if reply.append.is_some_and(|append| append.done.is_none_or(|(at, _)| at > i)) {
                        let detail =
                            format!("{name}: call {call} runs before its reply is journaled");
                        found.push(("tool", "unjournaled", detail));
                    }
                }
                _ => {}
            }
        }
    }

    /// The result a call is answered with is what became of it.
    fn results(&self, life: &Life, tools: &Tools<'_>, found: &mut Found) {
        let name = self.name(life.agent);
        for (at, append) in self.appends_of(life) {
            let interrupted =
                append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)));
            let messages = append.events.iter().filter_map(|event| match &**event {
                Event::MessageAppended(m) => Some(&m.message),
                _ => None,
            });
            for result in messages.flat_map(|m| &m.content).filter_map(|b| b.as_tool_result()) {
                let text = render_text(&result.content);
                let reply = self.replies(life, at).next();
                let is_missing = reply.iter().any(|reply| {
                    let offered = match reply.append {
                        Some(_) => self.offered(life, reply.message),
                        None => TOOLS.to_vec(),
                    };
                    reply.uses(&result.id).any(|tool_use| !offered.contains(&&*tool_use.name))
                });
                let mine = |tool: &&Tool<'_>| {
                    tool.agent == life.agent && tool.id == Some(&result.id) && !tool.invoked
                };
                let ran = |text: &str, good: bool| {
                    tools.values().filter(mine).any(|tool| match tool.result {
                        Some(Ok(result)) => good && result == text,
                        Some(Err(result)) => !good && result == text,
                        None => false,
                    })
                };
                let stopped = || {
                    let stops = self.stops(life, at);
                    let shut = |(_, _, stop): &(_, _, &Stopping)| {
                        matches!(stop, Stopping::Shutdown(_) | Stopping::DropHarness)
                    };
                    (stops.iter().any(shut), stops.iter().any(|stop| !shut(stop)))
                };
                let kind = result.error_kind.as_ref();
                let good = match &*text {
                    "orphan" => kind.is_none() && self.is_moves(life.agent),
                    "cancelled" => {
                        let (_, cancelled) = stopped();
                        let by_other = cancelled
                            || self.test_agent_stopped(life, at)
                            || self.belonging_to(life).into_iter().any(|over| {
                                self.call_ended(over, at)
                                    || over.agent != life.agent
                                        && over.ended.is_some_and(|ended| ended < at)
                            });
                        // The policy dropped its work, or returned with the call open.
                        let left = append.finishes() || self.drops_since_reply(life, at);
                        result.is_error
                            && match kind {
                                Some(ToolErrorKind::Cancelled) => interrupted || by_other || left,
                                Some(_) => false,
                                None => ran("cancelled", false),
                            }
                    }
                    text if text.starts_with("unknown outcome: ") => {
                        result.is_error
                            && kind == Some(&ToolErrorKind::UnknownOutcome)
                            && !interrupted
                            && stopped().0
                    }
                    text if text.starts_with("tool panicked: sim: ") => {
                        result.is_error && kind.is_none() && ran("panicked", false)
                    }
                    text if text.starts_with("unknown tool: ") => {
                        result.is_error && kind == Some(&ToolErrorKind::UnknownTool) && is_missing
                    }
                    text => kind.is_none() && ran(text, !result.is_error),
                };
                if !good {
                    let detail = format!(
                        "{name}: append #{at} answers {} with `{text}`, an error: {}, {kind:?}",
                        result.id, result.is_error
                    );
                    let cause = self.cause_of(life).and_then(|(_, cause, _)| cause);
                    let as_cancel = text == "cancelled" && cause == Some(CancelCause::Cancelled);
                    let tag = if as_cancel { "answer-to-shutdown-as-cancel" } else { "answer" };
                    found.push(("tool", tag, detail));
                }
            }
        }
    }

    /// Whether the policy of `life` dropped the call or the dispatch of its latest reply before
    /// `at`.
    pub(super) fn drops_since_reply(&self, life: &Life, at: usize) -> bool {
        let reply = self.replies(life, at).next();
        let elsewhere = reply.as_ref().is_some_and(|reply| is_elsewhere(reply.message));
        let made = reply.and_then(|reply| reply.append).map_or(life.from, |append| append.seen);
        let asked = self.between(life.from, made).filter(|(_, what)| match what {
            What::Session { agent, call, .. } if *agent == life.agent => match *call {
                "call" | "step" => !elsewhere,
                "append_reply" => elsewhere,
                _ => false,
            },
            _ => false,
        });
        let drops = |from: usize, to: usize| {
            self.between(from, to).any(|(_, what)| {
                matches!(what, What::SessionDropped {
                    agent,
                    call: "call" | "append_reply" | "step" | "dispatch", .. } if *agent == life.agent)
            })
        };
        let replies = |from: usize, to: usize| {
            self.appends_of(life).any(|(i, append)| {
                (from..to).contains(&i)
                    && append.events.iter().any(
                        |event| matches!(&**event, Event::MessageAppended(m) if m.stop.is_some()),
                    )
            })
        };
        // It may be that of a call dropped before the last, which waited for it.
        let asked: Vec<usize> = asked.map(|(asked, _)| asked).collect();
        let asked = asked.into_iter().rev().reduce(|next, before| {
            if drops(before, next) && !replies(before, made) { before } else { next }
        });
        drops(asked.unwrap_or(life.from), at)
    }

    /// A reply is journaled with its completion, which says what the call used, why it stopped and
    /// which turn it was.
    fn model_replies(&self, life: &Life, found: &mut Found) {
        let name = self.name(life.agent);
        let mut turn = match life.started.map(|started| &self.w.seen[started].what) {
            Some(What::PolicyStarted { state, .. }) => state.turn,
            _ => return,
        };
        for (at, append) in self.appends_of(life) {
            for (n, event) in append.events.iter().enumerate() {
                let Event::MessageAppended(m) = &**event else { continue };
                let next = append.events.get(n + 1).map(|event| &**event);
                match &m.stop {
                    None | Some(StopReason::Interrupted) => {
                        let completed = matches!(next, Some(Event::ModelCallCompleted(_)));
                        if completed || m.usage.is_some() {
                            let detail = format!("{name}: append #{at} completes no reply");
                            found.push(("model", "completion", detail));
                        }
                    }
                    Some(stop) => {
                        let good = match next {
                            Some(Event::ModelCallCompleted(_)) if is_elsewhere(&m.message) => false,
                            _ if is_elsewhere(&m.message) => {
                                m.usage.map(|usage| usage.input_tokens) == self.used(m)
                                    && m.counted == is_drawn(&m.message)
                            }
                            Some(Event::ModelCallCompleted(completed)) => {
                                completed.turn == Some(turn + 1)
                                    && completed.stop == *stop
                                    && Some(completed.usage) == m.usage
                                    && self.used(m) == Some(completed.usage.input_tokens)
                                    && !m.counted
                            }
                            _ => false,
                        };
                        if !good {
                            let detail = format!(
                                "{name}: append #{at} holds the reply of turn {}, then {next:?}",
                                turn + 1
                            );
                            found.push(("model", "completion", detail));
                        }
                    }
                }
                turn += u32::from(m.message.role == Role::Assistant);
            }
        }
    }

    /// A request checkpoints only a history that its context middleware changed.
    fn checkpoints(&self, life: &Life, found: &mut Found) {
        for (at, append) in self.appends_of(life) {
            for event in &append.events {
                let Event::ContextCheckpoint(checkpoint) = &**event else { continue };
                let last_call = self.between(life.from, at).filter_map(|(_, what)| match what {
                    What::Session { agent, call, .. } if *agent == life.agent && *call != TRY => {
                        Some(*call)
                    }
                    _ => None,
                });
                // One that was dropped may be journaled by the start of the next call.
                let dropped = self.between(life.from, at).filter(|(_, what)| {
                    matches!(what, What::SessionDropped { agent, call: "checkpoint", .. }
                        if *agent == life.agent)
                });
                let left = dropped.last().is_some_and(|(dropped, _)| {
                    let checkpoints = |e: &Arc<Event>| matches!(&**e, Event::ContextCheckpoint(_));
                    !self.appends_of(life).any(|(i, append)| {
                        (dropped..at).contains(&i) && append.events.iter().any(checkpoints)
                    })
                });
                if last_call.last() == Some("checkpoint") || left {
                    continue;
                }
                let before = replay(self.records_at(life.agent, at)).history;
                if texts(&before) == texts(&checkpoint.messages) {
                    let detail = format!(
                        "{}: append #{at} checkpoints the history as it was",
                        self.name(life.agent)
                    );
                    found.push(("checkpoint", "needless", detail));
                }
            }
        }
    }

    /// The input tokens of the call that gave `reply`, which is the number its text holds.
    fn used(&self, reply: &harness_core::event::MessageAppended) -> Option<u64> {
        let text = reply.message.text();
        text.rsplit(' ').next()?.parse().ok()
    }

    /// A sample is journaled before it returns.
    fn samples(&self, life: &Life, found: &mut Found) {
        let end = life.ended.unwrap_or(life.to).max(life.from);
        let mut returned = 0;
        for (i, what) in self.between(life.from, end) {
            if !matches!(what, What::SessionEnded { agent, call: "sample", error: None, .. }
                if *agent == life.agent)
            {
                continue;
            }
            returned += 1;
            let journaled = self
                .appends_of(life)
                .filter(|(_, append)| append.done.is_some_and(|(at, _)| at < i))
                .flat_map(|(_, append)| &append.events)
                .filter(|e| matches!(&***e, Event::ModelCallCompleted(c) if c.turn.is_none()))
                .count();
            if journaled < returned {
                let detail = format!(
                    "{}: {returned} samples returned by #{i}, and {journaled} were journaled",
                    self.name(life.agent)
                );
                found.push(("model", "sample", detail));
                return;
            }
        }
    }

    /// A call made with `Cx::invoke_tool` returns what the tool did, after the sub-agents of the
    /// call have finished.
    fn invocations(&self, tools: &Tools<'_>, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Invoked { agent, run, stopped, result } = &seen.what else { continue };
            let (Ok(text) | Err(text)) = result;
            let name = self.name(*agent);
            let number = text.strip_prefix("result ").and_then(|n| n.parse::<u64>().ok());
            let invoked = |tool: &&Tool<'_>| tool.agent == *agent && tool.invoked && tool.begun < i;
            let did = || tools.values().filter(invoked).any(|tool| tool.result == Some(result));
            let good = match number.and_then(|number| tools.get(&number)) {
                Some(tool) => {
                    invoked(&tool) && tool.result.is_some_and(|did| did.is_ok() == result.is_ok())
                }
                None if text.starts_with("tool panicked: sim: ") => {
                    tools.values().filter(invoked).any(|tool| matches!(tool.result, Some(Err(_))))
                }
                // Nothing stopped the call, whatever its tool heard elsewhere. The token of the
                // call that made it does not say so of a stop that is put off.
                None if !stopped && !self.has_to_finish(*agent, i) => did(),
                None => {
                    let life = self.life_of(*agent, i);
                    // What a policy leaves in the background is stopped once the policy ends.
                    let over = |life: &Life| {
                        life.started != Some(*run) || life.ended.is_some_and(|ended| ended < i)
                    };
                    (text == "cancelled" || did())
                        && life.is_none_or(|life| {
                            !self.is_sound(life)
                                || over(life)
                                || self.may_stop(life, i)
                                || self.call_over(life, i)
                        })
                }
            };
            if !good {
                let detail = format!("{name}: a call by a tool returned {result:?} at #{i}");
                found.push(("invoke", "result", detail));
            }
            let Some(number) = number else { continue };
            let left = self.lives.iter().find(|life| {
                life.lifetime == Lifetime::Call
                    && life.kept
                    && self.spawned_under(life) == Some(number)
                    && self.is_unfinished(life, i)
            });
            if let Some(left) = left {
                let detail = format!(
                    "{name}: call {number} returned before {} finished",
                    self.name(left.agent)
                );
                found.push(("sub-agent-outlives-call", "invoked", detail));
            }
        }
    }

    /// Whether a call of `life` ended before `at`, which stops what still runs under it.
    pub(super) fn call_over(&self, life: &Life, at: usize) -> bool {
        self.between(life.from, at).any(|(_, what)| match what {
            What::ToolEnded { agent, .. } => *agent == life.agent,
            What::LayerEnded { .. } => true,
            _ => false,
        })
    }

    /// The call of a tool or of a middleware `life` was spawned under.
    pub(super) fn spawned_under(&self, life: &Life) -> Option<u64> {
        match &self.w.seen[life.asked].what {
            What::Spawning { call, .. } => *call,
            _ => None,
        }
    }

    /// Whether the policy of `life` started, and it had not finished by `at`.
    fn is_unfinished(&self, life: &Life, at: usize) -> bool {
        let done = life.finish.and_then(|finish| self.appends[&finish].done);
        life.started.is_some_and(|started| started < at) && done.is_none_or(|(done, _)| done > at)
    }

    /// How many samples of `agent` run together at `at`.
    fn samples_at(&self, agent: AgentId, at: usize) -> usize {
        let mut open = BTreeSet::new();
        for (_, what) in self.between(0, at) {
            match what {
                What::Session { agent: a, call: "sample", op } if *a == agent => {
                    open.insert(op);
                }
                What::SessionEnded { op, .. } | What::SessionDropped { op, .. } => {
                    open.remove(op);
                }
                _ => {}
            }
        }
        open.len()
    }

    /// The history a context update or a model call leads to is journaled once the sub-agents its
    /// middleware spawned have finished.
    fn layers_wait(&self, found: &mut Found) {
        for life in self.sound().filter(|life| life.lifetime == Lifetime::Call && life.kept) {
            let (Some(parent), Some(call)) = (life.parent, self.spawned_under(life)) else {
                continue;
            };
            let ended =
                self.between(life.asked, self.w.seen.len()).find_map(|(i, what)| match what {
                    What::LayerEnded { call: c, .. } if *c == call => Some(i),
                    _ => None,
                });
            let Some(ended) = ended else { continue };
            let next = self.between(ended, self.end_of(life.phase)).find(|(_, what)| match what {
                What::Append { agent, events, .. } if *agent == parent => events.iter().any(|e| {
                    matches!(&**e, Event::MessageAppended(_) | Event::ContextCheckpoint(_))
                }),
                What::LayerStarted { agent, .. } => *agent == parent,
                What::SessionDropped { agent, .. } => *agent == parent,
                _ => false,
            });
            if let Some((next, what)) = next
                && !matches!(what, What::SessionDropped { .. })
                && self.samples_at(parent, next) < 2
                && self.is_unfinished(life, next)
                && !self.drops_before(parent, ended)
            {
                let detail = format!(
                    "the agent went on at #{next} before {} finished, of call {call}",
                    self.name(life.agent)
                );
                found.push(("sub-agent-outlives-call", "layer", detail));
            }
        }
    }

    fn drops_before(&self, agent: AgentId, at: usize) -> bool {
        self.between(0, at)
            .any(|(_, what)| matches!(what, What::SessionDropped { agent: a, .. } if *a == agent))
    }

    /// A stop ends the calls under way at once: none is left when time passes.
    fn stopped_calls(&self, tools: &Tools<'_>, found: &mut Found) {
        let mut calls: Vec<(u64, AgentId, usize, Option<usize>, bool)> = tools
            .iter()
            .map(|(call, tool)| (*call, tool.agent, tool.begun, tool.ended, tool.invoked))
            .collect();
        for (i, seen) in self.w.seen.iter().enumerate() {
            if let What::LayerStarted { agent, call } = &seen.what {
                let ended = self.between(i, self.w.seen.len()).find_map(|(at, what)| match what {
                    What::LayerEnded { call: c, .. } if c == call => Some(at),
                    _ => None,
                });
                calls.push((*call, *agent, i, ended, false));
            }
        }
        for (call, agent, begun, ended, invoked) in calls {
            let Some(life) = self.life_of(agent, begun).filter(|life| self.is_sound(life)) else {
                continue;
            };
            if self.polled_late(begun, ended) {
                continue;
            }
            let end = ended.unwrap_or(self.end_of(life.phase) - 1);
            let over = self.belonging_to(life);
            let mut stops = self.between(begun, end).filter(|(at, what)| {
                let What::Stopping { runtime, stop } = what else { return false };
                let stops = match stop {
                    Stopping::Shutdown(_) | Stopping::DropHarness => true,
                    Stopping::Cancel(agent) => over.iter().any(|life| life.agent == *agent),
                    Stopping::Interrupt(agent, _, of) => {
                        *agent == life.agent
                            && !invoked
                            && self.found_work(*at)
                            && self.is_for_its_work(life, *of, *at)
                    }
                    Stopping::CloseInbox(_) => false,
                };
                stops
                    && *runtime == life.runtime
                    && (matches!(stop, Stopping::Shutdown(_) | Stopping::DropHarness)
                        || self.stopped_at(*at).is_some())
            });
            let by = |stop| self.at(stop) + self.waits_for(tools, call, agent, stop, end);
            if let Some((stop, _)) = stops.find(|(stop, _)| self.at(end) > by(*stop)) {
                let detail = format!(
                    "{}: call {call} went on after the stop at #{stop}, until #{end}",
                    self.name(agent)
                );
                found.push(("stop", "ignored", detail));
            }
        }
    }

    /// Whether the interrupt seen at `stop` found its agent at work.
    fn found_work(&self, stop: usize) -> bool {
        self.between(stop, self.w.seen.len()).find_map(|(_, what)| match what {
            What::Interrupted { stop: s, waiting, .. } if *s == stop => {
                Some(*waiting == Some(false))
            }
            _ => None,
        }) == Some(true)
    }

    /// A call an earlier run left open is answered with what its tool recovers.
    pub(super) fn recovered(
        &self,
        life: &Life,
        before: &[Arc<Message>],
        kept: &BTreeSet<String>,
        found: &mut Found,
    ) {
        let Some(results) = self.appends[&life.from].events.iter().find_map(|e| match &**e {
            Event::MessageAppended(m) if m.message.role == Role::Tool => Some(&m.message),
            _ => None,
        }) else {
            return;
        };
        let Some(asked) = before.iter().rfind(|message| message.role == Role::Assistant) else {
            return;
        };
        let panicked = self.fired(life.agent, Io::Recover, &[Fault::Panic], life.asked..life.to);
        for result in results.content.iter().filter_map(|b| b.as_tool_result()) {
            let text = render_text(&result.content);
            if kept.contains(&result.id) {
                let detail = format!(
                    "{}: the resume at #{} answers {}, which stays parked",
                    self.name(life.agent),
                    life.from,
                    result.id
                );
                found.push(("park", "answered", detail));
            }
            let mut uses = asked.tool_uses().into_iter().filter(|u| u.id == result.id);
            let Some(tool_use) = uses.next() else { continue };
            let recovers = TOOLS.contains(&&*tool_use.name)
                && tool_use.input.get("recovers").and_then(Value::as_bool) == Some(true);
            let good = match &*text {
                "recovered" => recovers && !result.is_error,
                text if text.starts_with("unknown outcome: ") => {
                    let kind = result.error_kind.as_ref();
                    !recovers && result.is_error && kind == Some(&ToolErrorKind::UnknownOutcome)
                }
                text if text.starts_with("tool panicked while recovering: sim: ") => {
                    panicked && result.is_error
                }
                _ => false,
            };
            if !good && uses.next().is_none() {
                let detail = format!(
                    "{}: the resume at #{} answers {} with `{text}`, and its tool recovers: \
                     {recovers}",
                    self.name(life.agent),
                    life.from,
                    result.id
                );
                found.push(("tool", "recovered", detail));
            }
        }
    }
}
