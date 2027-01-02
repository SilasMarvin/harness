//! What a tool call that runs a sub-agent with `Cx::call_agent` is promised.

use std::collections::BTreeMap;

use harness_core::AgentId;
use harness_core::Event;
use harness_core::RunEnd;

use super::Checker;
use super::of;
use crate::world::Outcome;
use crate::world::What;

/// A call: of its agent, the one that the model asked for in a record, or that another tool made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Call<'a> {
    Asked(AgentId, u64, &'a str),
    Invoked(u64),
}

impl Checker<'_> {
    /// A call has one sub-agent for each key, also when it runs again, and no other call has it.
    /// One that has ended is not run again, and what the call is told of it is what the journal
    /// says.
    pub(super) fn call_agents(&mut self) {
        let tools = self.tool_calls();
        let mut found = Vec::new();
        let mut ids = BTreeMap::new();
        let mut whose = BTreeMap::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            match &seen.what {
                What::CallAgent { agent, call: Some(call), key, id, .. } => {
                    let Some(tool) = tools.get(call) else { continue };
                    // Its turn is over with it, and it can start nothing.
                    if tool.ended.is_some_and(|ended| ended < i) {
                        continue;
                    }
                    let asked = of(&self.w.records, *agent).filter(|record| {
                        record.append < tool.begun
                            && matches!(&*record.event, Event::MessageAppended(m)
                                if m.message.tool_uses().iter().any(|u| Some(&*u.id) == tool.id))
                    });
                    let call = match (tool.invoked, asked.last(), tool.id) {
                        (true, ..) => Call::Invoked(*call),
                        (false, Some(asked), Some(id)) => Call::Asked(*agent, asked.seq, id),
                        _ => continue,
                    };
                    let first = ids.entry((call, *key)).or_insert(*id);
                    if first != id {
                        let detail = format!("#{i}: {id} for {call:?}, which had {first}");
                        found.push(("another", detail));
                    }
                    let owner = whose.entry(*id).or_insert((call, *key));
                    if *owner != (call, *key) {
                        let detail = format!("#{i}: {id} for {call:?}, and for {owner:?}");
                        found.push(("shared", detail));
                    }
                }
                What::CallAgentResumed { start } => {
                    let Some(life) = self.lives.iter().find(|life| life.asked == *start) else {
                        continue;
                    };
                    // Another runtime may write that it stopped it after it has ended.
                    if self.shared.contains(&life.agent) {
                        continue;
                    }
                    let end = self.last_end(life.agent, life.from);
                    if matches!(end, Some(RunEnd::Done(_) | RunEnd::Failed(_))) {
                        let name = self.name(life.agent);
                        found.push(("again", format!("{name} had ended before #{start}: {end:?}")));
                    }
                }
                What::CallAgentEnded { run, result: Outcome::Ok(result) } => {
                    let What::CallAgent { id, .. } = &self.w.seen[*run].what else { continue };
                    let said = match self.last_end(*id, i) {
                        Some(RunEnd::Done(message)) => Some(Ok(message.text())),
                        Some(RunEnd::Failed(failure)) => Some(Err(failure.error)),
                        _ => None,
                    };
                    if said.as_ref() != Some(result) {
                        let name = self.name(*id);
                        let detail = format!("#{i}: {name} ended with {result:?}, not {said:?}");
                        found.push(("result", detail));
                    }
                }
                _ => {}
            }
        }
        for (tag, detail) in found {
            self.broke("call-agent", tag, detail);
        }
    }

    /// How the last run of `agent` ended, by the records that the journal held at `at`.
    fn last_end(&self, agent: AgentId, at: usize) -> Option<RunEnd> {
        let kept = |append| self.appends[append].kept.is_some_and(|(kept, _)| kept < at);
        let last = of(&self.w.records, agent)
            .filter(|record| kept(&record.append))
            .filter(|record| {
                matches!(&*record.event, Event::AgentSpawned(_) | Event::AgentFinished(_))
            })
            .last()?;
        match &*last.event {
            Event::AgentFinished(finished) => Some(finished.end()),
            _ => None,
        }
    }
}
