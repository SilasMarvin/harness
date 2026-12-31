//! What a tool call that parks is promised, and what a timer of a `Cx` is.

use std::collections::BTreeSet;

use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::Role;
use harness_core::render_text;

use super::Checker;
use super::Life;
use super::calls::Tool;
use super::of;
use crate::world::Outcome;
use crate::world::What;

type Found = Vec<(&'static str, &'static str, String)>;

/// A use of `Cx::parked`.
pub(super) struct Park<'a> {
    agent: AgentId,
    pub(super) call: Option<u64>,
    begun: usize,
    /// Where what it guards started, and ended.
    guarded: Option<usize>,
    over: Option<usize>,
    pub(super) ended: Option<(usize, &'a Outcome<()>)>,
}

/// The tool uses that are open and parked once `events` have happened.
pub(super) fn parked<'a>(events: impl Iterator<Item = &'a Event>) -> BTreeSet<String> {
    let mut parked = BTreeSet::new();
    for event in events {
        match event {
            Event::ToolCallParked(call) => _ = parked.insert(call.tool_use.clone()),
            Event::ToolCallUnparked(call) => _ = parked.remove(&call.tool_use),
            Event::MessageAppended(m) if m.message.role == Role::Assistant => parked.clear(),
            Event::MessageAppended(m) => {
                for result in m.message.content.iter().filter_map(|b| b.as_tool_result()) {
                    parked.remove(&result.id);
                }
            }
            _ => {}
        }
    }
    parked
}

impl Checker<'_> {
    pub(super) fn parks(&mut self) {
        let mut found = Found::new();
        self.waits_parked(&mut found);
        for life in self.sound() {
            self.parked_calls(life, &mut found);
        }
        self.sleeps(&mut found);
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::TookTooDeep { agent, content, error } = &seen.what else { continue };
            let refused = match error {
                Some(Error::Serde(_)) => !content,
                Some(Error::Failed(why)) => *content && why.contains("levels deep"),
                _ => false,
            };
            if !refused {
                let detail = format!("{} at #{i}: {error:?}", self.name(*agent));
                found.push((if *content { "message" } else { "record" }, "too-deep", detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// Whether the calls of `agent` that park stay open when it stops.
    fn keeps_parked(&self, agent: AgentId) -> bool {
        self.entry(agent).is_some_and(|plan| plan.keeps_parked)
    }

    /// The calls of `agent` that its records up to the append `to` leave open and parked, if it
    /// keeps them.
    pub(super) fn kept_parked(&self, agent: AgentId, to: usize) -> BTreeSet<String> {
        if !self.keeps_parked(agent) {
            return BTreeSet::new();
        }
        let records = of(&self.w.records, agent).filter(|record| record.append <= to);
        parked(records.map(|record| &*record.event))
    }

    pub(super) fn parks_seen(&self) -> Vec<Park<'_>> {
        let mut parks: Vec<(u64, Park<'_>)> = Vec::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            if let What::Parking { agent, call, park } = seen.what {
                let (guarded, over, ended) = (None, None, None);
                parks.push((park, Park { agent, call, begun: i, guarded, over, ended }));
                continue;
            }
            let (What::ParkBegun { park } | What::ParkOver { park } | What::ParkEnded { park, .. }) =
                &seen.what
            else {
                continue;
            };
            let Some((_, of)) = parks.iter_mut().find(|(number, _)| number == park) else {
                continue;
            };
            match &seen.what {
                What::ParkBegun { .. } => of.guarded = Some(i),
                What::ParkOver { .. } => of.over = Some(i),
                What::ParkEnded { result, .. } => of.ended = Some((i, result)),
                _ => {}
            }
        }
        parks.into_iter().map(|(_, park)| park).collect()
    }

    /// Only a call that answers the model parks, once at a time and if its agent keeps such calls.
    /// What it guards starts once that is journaled, and the call goes on once it is journaled that
    /// it waits no longer.
    fn waits_parked(&self, found: &mut Found) {
        let tools = self.tool_calls();
        let parks = self.parks_seen();
        for (n, park) in parks.iter().enumerate() {
            let Some(life) = self.life_of(park.agent, park.begun) else { continue };
            if !self.is_sound(life) {
                continue;
            }
            let name = self.name(park.agent);
            let mut wrong = |tag, detail| {
                found.push(("park", tag, format!("{name} at #{}: {detail}", park.begun)))
            };
            let tool: Option<&Tool<'_>> = park.call.and_then(|call| tools.get(&call));
            let tool = tool.filter(|tool| !tool.invoked && self.keeps_parked(park.agent));
            let ended = park.ended.map_or(usize::MAX, |(ended, _)| ended);
            let beside = parks.iter().enumerate().any(|(m, other)| {
                m != n
                    && (other.agent, other.call) == (park.agent, park.call)
                    && other.begun < ended
                    && other.ended.is_none_or(|(ended, _)| ended > park.begun)
            });
            let Some(id) = tool.and_then(|tool| tool.id) else {
                if park.guarded.is_some()
                    || matches!(
                        park.ended,
                        Some((_, Outcome::Ok(()) | Outcome::Err(Error::Journal(_))))
                    )
                {
                    wrong("allowed", "it parked, and may not".into());
                }
                continue;
            };
            let journaled = |after: usize, before: usize, parks: bool| {
                self.appends_of(life).any(|(_, append)| {
                    append.done.is_some_and(|(done, ok)| ok && after < done && done < before)
                        && append.events.iter().any(|event| match &**event {
                            Event::ToolCallParked(call) => parks && call.tool_use == id,
                            Event::ToolCallUnparked(call) => !parks && call.tool_use == id,
                            _ => false,
                        })
                })
            };
            // A call that an earlier run left parked is so already.
            let is_parked = |at| {
                let records = self.told_of(&self.records_at(life.agent, at), at);
                parked(records.iter().map(|record| &*record.event)).contains(id)
            };
            if let Some(guarded) = park.guarded
                && !journaled(park.begun, guarded, true)
                && !is_parked(guarded)
            {
                wrong("unjournaled", format!("it waits at #{guarded}, and is not yet parked"));
            }
            let Some((ended, result)) = park.ended else { continue };
            // A call that is over parks no more.
            let over = tool.is_some_and(|tool| tool.ended.is_some_and(|over| over < ended));
            let good = match result {
                Outcome::Dropped => continue,
                Outcome::Ok(()) => {
                    if park.over.is_none_or(|over| !journaled(over, ended, false)) {
                        let detail = format!("it goes on at #{ended}, and is not yet unparked");
                        wrong("unjournaled", detail);
                    }
                    true
                }
                Outcome::Err(Error::Failed(_)) => beside || over,
                Outcome::Err(Error::Cancelled) => over || self.may_stop(life, ended),
                Outcome::Err(Error::Journal(_)) => {
                    life.failure.is_some_and(|failure| failure < ended)
                }
                Outcome::Err(_) => over,
            };
            if !good {
                wrong("refused", format!("nothing explains {result:?} at #{ended}"));
            }
        }
    }

    /// Whether a tool of `life` itself failed with `cancelled` before `at`.
    fn says_cancelled(&self, life: &Life, at: usize) -> bool {
        self.between(life.from, at).any(|(_, what)| {
            matches!(what, What::ToolEnded { agent, result: Some(Err(text)), .. }
                if *agent == life.agent && text == "cancelled")
        })
    }

    /// A parked call that has not returned stays open unless its agent is cancelled or interrupted,
    /// or drops its work. In these cases it does not.
    fn parked_calls(&self, life: &Life, found: &mut Found) {
        let name = self.name(life.agent);
        let mut open = self.kept_parked(life.agent, life.from);
        for (at, append) in self.appends_of(life) {
            let interrupted =
                append.events.iter().any(|event| matches!(&**event, Event::AgentInterrupted(_)));
            for event in &append.events {
                let mut wrong = |tag, detail| {
                    found.push(("park", tag, format!("{name}, append #{at}: {detail}")))
                };
                match &**event {
                    Event::ToolCallParked(call) if !open.insert(call.tool_use.clone()) => {
                        wrong("twice", format!("{} was parked already", call.tool_use));
                    }
                    Event::ToolCallUnparked(call) if !open.remove(&call.tool_use) => {
                        wrong("twice", format!("{} was not parked", call.tool_use));
                    }
                    Event::MessageAppended(m) if m.message.role == Role::Assistant => open.clear(),
                    Event::MessageAppended(m) => {
                        for result in m.message.content.iter().filter_map(|b| b.as_tool_result()) {
                            if !open.remove(&result.id) {
                                continue;
                            }
                            let text = render_text(&result.content);
                            let stopped = interrupted
                                || self.is_cancelled(life, at)
                                || self.drops_since_reply(life, at);
                            if text.starts_with("unknown outcome: ") {
                                wrong("answered", format!("{} got `{text}`", result.id));
                            } else if text == "cancelled"
                                && !stopped
                                && !self.says_cancelled(life, at)
                            {
                                wrong("answered", format!("nothing stopped {}", result.id));
                            }
                        }
                    }
                    Event::AgentFinished(finished)
                        if finished.cancel_cause == Some(harness_core::CancelCause::Cancelled)
                            && !open.is_empty()
                            && life.failure.is_none() =>
                    {
                        wrong("left-open", format!("it was cancelled, and leaves {open:?} open"));
                    }
                    Event::AgentFinished(_)
                        if !open.is_empty()
                            && life.failure.is_none()
                            && self.drops_since_reply(life, at)
                            && !self.stopped_with_calls(life, at) =>
                    {
                        let detail = format!("its dispatch was dropped, and leaves {open:?} open");
                        wrong("left-open", detail);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Whether a stop of `life` before `at` may have come before the last of its calls ended, which
    /// one does once what it wrote is durable, its parks and its result, and its sub-agents are
    /// over.
    fn stopped_with_calls(&self, life: &Life, at: usize) -> bool {
        let ended = self.between(life.from, at).filter(
            |(_, what)| matches!(what, What::ToolEnded { agent, .. } if *agent == life.agent),
        );
        let of_a_call = |event: &Event| match event {
            Event::ToolCallParked(_) | Event::ToolCallUnparked(_) => true,
            Event::MessageAppended(m) => m.message.role == Role::Tool,
            _ => false,
        };
        let writes = self.appends_of(life).filter(|(asked, append)| {
            *asked < at && append.events.iter().any(|event| of_a_call(event))
        });
        let sub_agents = self.lives.iter().filter(|sub| {
            (sub.parent, sub.lifetime) == (Some(life.agent), Lifetime::Call)
                && (life.from..at).contains(&sub.from)
        });
        let finishes = sub_agents.filter_map(|sub| self.appends.get(&sub.finish?));
        let writes = writes.map(|(_, append)| append).chain(finishes);
        let durable = writes.filter_map(|append| append.done.map(|(done, _)| done));
        let ended = ended.map(|(i, _)| i).chain(durable).map(|i| self.at(i)).max();
        self.stops(life, at).iter().any(|(begun, ..)| Some(self.at(*begun)) <= ended)
    }

    /// A timer ends once its time has passed, whatever became of its agent.
    fn sleeps(&self, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Sleeping { sleep, micros } = seen.what else { continue };
            let due = seen.at + micros;
            let slept = self.between(i, self.w.seen.len()).find_map(|(at, what)| match what {
                What::Slept { sleep: s, over } if *s == sleep => Some((at, *over)),
                _ => None,
            });
            let good = match slept {
                _ if self.polled_late(i, slept.map(|(at, _)| at)) => {
                    slept.is_none_or(|(at, over)| !over || self.at(at) >= due)
                }
                Some((at, true)) => self.at(at) == due,
                Some((at, false)) => self.at(at) <= due,
                None => {
                    let phase = self.w.seen.iter().skip(i).take_while(|s| s.phase == seen.phase);
                    phase.last().is_none_or(|last| last.at <= due)
                }
            };
            if !good {
                let detail = format!("the one at #{i} for {micros}µs ended: {slept:?}");
                found.push(("sleep", "", detail));
            }
        }
    }
}
