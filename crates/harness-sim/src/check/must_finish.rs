//! What a tool call that must finish is promised.

use harness_core::AgentId;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::render_text;

use super::Checker;
use super::Life;
use super::calls::Found;
use super::calls::Tools;
use crate::plan::Micros;
use crate::world::Outcome;
use crate::world::Stopping;
use crate::world::What;

impl Checker<'_> {
    /// Only a cancel, a shutdown whose grace is over or the drop of the harness stops such a call,
    /// unless it is parked. An interrupt is journaled after it has ended, and its result is the one
    /// it returned.
    pub(super) fn must_finish(&self, tools: &Tools<'_>, found: &mut Found) {
        let parks = self.parks_seen();
        for (call, tool) in tools.iter().filter(|(_, tool)| tool.must_finish) {
            let life = self.life_of(tool.agent, tool.begun).filter(|life| self.is_sound(life));
            let Some(life) = life else { continue };
            let ended = tool.ended.unwrap_or(self.end_of(life.phase) - 1);
            let name = self.name(tool.agent);
            // Whoever invoked a call may have dropped it.
            let dropped = tool.ended.is_some() && tool.result.is_none() && !tool.invoked;
            let parked = parks.iter().any(|park| {
                park.call == Some(*call) && !matches!(park.ended, Some((_, Outcome::Ok(()))))
            });
            if (tool.stopped || dropped) && !parked && !self.is_forced(life, ended) {
                let detail = format!("{name}: nothing but force may stop call {call}");
                found.push(("must-finish", "stopped", detail));
            }
            if tool.invoked {
                continue;
            }
            let asked = self.appends_of(life).filter(|(at, _)| *at > tool.begun);
            for (at, append) in asked {
                let interrupted =
                    append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)));
                if at < ended && interrupted {
                    let detail =
                        format!("{name}: append #{at} reports an interrupt while call {call} runs");
                    found.push(("must-finish", "reported", detail));
                }
                let messages = append.events.iter().filter_map(|event| match &**event {
                    Event::MessageAppended(m) => Some(&m.message),
                    _ => None,
                });
                let mut results =
                    messages.flat_map(|m| &m.content).filter_map(|block| block.as_tool_result());
                let Some(result) = results.find(|result| Some(&*result.id) == tool.id) else {
                    continue;
                };
                let twins = tools.values().filter(|other| {
                    other.agent == tool.agent && other.id == tool.id && other.begun < at
                });
                let text = render_text(&result.content);
                if let Some(Ok(returned)) = tool.result
                    && text == "cancelled"
                    && twins.count() == 1
                {
                    let detail =
                        format!("{name}: append #{at} answers call {call}, `{returned}`, `{text}`");
                    found.push(("must-finish", "answer", detail));
                }
                break;
            }
        }
    }

    /// Whether something may have stopped by `at` even the calls of `life` that must finish.
    fn is_forced(&self, life: &Life, at: usize) -> bool {
        let over = |(begun, _, stop): &(usize, _, &Stopping)| match stop {
            Stopping::Shutdown(grace) => self.at(*begun) + grace <= self.at(at),
            _ => true,
        };
        self.stops(life, at).iter().any(over) || self.test_agent_stopped(life, at)
    }

    /// Whether a call that must finish ran as `life` was spawned, to end with a call of its parent.
    pub(super) fn is_kept_by_call(&self, life: &Life) -> bool {
        life.lifetime == Lifetime::Call
            && life.parent.is_some_and(|parent| self.has_to_finish(parent, life.asked))
    }

    /// Whether a call of `agent` that must finish ran at `at`.
    pub(super) fn has_to_finish(&self, agent: AgentId, at: usize) -> bool {
        self.tool_calls().values().any(|tool| {
            tool.must_finish
                && tool.agent == agent
                && tool.begun < at
                && tool.ended.is_none_or(|ended| ended > at)
        })
    }

    /// Whether `call` has ended by `at`, and a call that must finish and may be in it has not.
    pub(super) fn is_outlived(&self, tools: &Tools<'_>, call: u64, at: usize) -> bool {
        let Some(outer) = tools.get(&call) else { return false };
        let Some(over) = outer.ended.filter(|ended| *ended < at) else { return false };
        // Of those of one agent, it is not seen which call invoked which.
        tools.values().any(|tool| {
            tool.agent == outer.agent
                && tool.invoked
                && tool.must_finish
                && (outer.begun..over).contains(&tool.begun)
                && tool.ended.is_none_or(|ended| ended > at)
        })
    }

    /// How long after the stop seen at `stop` call `call` of `agent`, which ended at `end`, may go
    /// on: for as long as it, or the last call that must finish and is in it or around it, takes
    /// to, or is given.
    pub(super) fn waits_for(
        &self,
        tools: &Tools<'_>,
        call: u64,
        agent: AgentId,
        stop: usize,
        end: usize,
    ) -> Micros {
        let given = match &self.w.seen[stop].what {
            What::Stopping { stop: Stopping::Interrupt(..), .. } => Micros::MAX,
            What::Stopping { stop: Stopping::Shutdown(grace), .. } => *grace,
            _ => 0,
        };
        let call = tools.get(&call);
        let last = if call.is_some_and(|call| call.must_finish) {
            end
        } else {
            // Of those of one agent, it is not seen which call invoked which.
            let invoked = call.is_some_and(|call| call.invoked);
            let nested = tools.values().filter(|tool| {
                tool.agent == agent
                    && tool.must_finish
                    && (tool.invoked || invoked)
                    && tool.begun < end
            });
            let ends = nested.map(|tool| tool.ended.unwrap_or(end).min(end));
            ends.max().unwrap_or(stop).max(stop)
        };
        given.min(self.at(last) - self.at(stop))
    }
}
