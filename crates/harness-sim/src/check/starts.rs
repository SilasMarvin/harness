//! What whoever starts, resumes or abandons an agent, or shuts its runtime down, is promised.

use std::sync::Arc;

use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::DeliveryId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Role;

use super::Append;
use super::Checker;
use super::Life;
use super::elsewhere;
use super::of;
use super::replay;
use super::rules;
use super::texts;
use crate::plan::Io;
use crate::sched::End;
use crate::world::Outcome;
use crate::world::Seen;
use crate::world::Stopping;
use crate::world::What;

type Found = Vec<(&'static str, &'static str, String)>;

impl Checker<'_> {
    pub(super) fn starts(&mut self) {
        let mut found = Found::new();
        for life in &self.lives {
            self.start(life, &mut found);
            self.runs_alone(life, &mut found);
        }
        for append in self.appends.values() {
            self.writes_nothing_after_refusal(append, &mut found);
        }
        self.refused_starts(&mut found);
        self.late_starts(&mut found);
        self.live_counts(&mut found);
        self.test_agents(&mut found);
        self.shutdowns(&mut found);
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// The append that starts an agent says where it belongs, and holds what it starts with.
    fn start(&self, life: &Life, found: &mut Found) {
        let append = &self.appends[&life.from];
        let Some(spawned) = append.starts() else { return };
        let name = self.name(life.agent);
        let history: Vec<Arc<Message>> = append
            .events
            .iter()
            .filter_map(|event| match &**event {
                Event::MessageAppended(m) => Some(m.message.clone()),
                _ => None,
            })
            .collect();
        let mut wrong = |tag, detail| found.push(("start", tag, format!("{name}: {detail}")));
        let tool_use_of = |call: Option<u64>| {
            self.w.seen.iter().find_map(|seen| match &seen.what {
                What::ToolStarted { call: c, tool_use, .. } if Some(*c) == call => tool_use.clone(),
                _ => None,
            })
        };
        match &self.w.seen[life.asked].what {
            What::Spawning { runtime, parent, lifetime, call, seed, into, .. } => {
                if into.is_some_and(|into| into != life.agent) {
                    wrong("inbox", "it does not have the id of the inbox it was to take".into());
                }
                if *runtime != life.runtime {
                    let detail = format!(
                        "runtime {runtime} spawned it, and runtime {} has it",
                        life.runtime
                    );
                    wrong("other-runtime", detail);
                }
                if texts(&history) != texts(seed) {
                    let detail =
                        format!("it starts with {:?}, not {:?}", texts(&history), texts(seed));
                    wrong("seed", detail);
                }
                let ancestors = self.ancestors_under(*parent);
                if spawned.lineage.ancestors() != ancestors {
                    let detail = format!(
                        "its ancestors are {:?}, not {:?}",
                        self.name_of_all(spawned.lineage.ancestors()),
                        self.name_of_all(&ancestors)
                    );
                    wrong("lineage", detail);
                }
                let tool_use = tool_use_of(*call);
                if spawned.lifetime != Some(*lifetime)
                    || spawned.tool_use != tool_use
                    || spawned.resumed
                {
                    let detail = format!(
                        "{spawned:?}, asked for with {lifetime:?} by tool use {tool_use:?}"
                    );
                    wrong("spawned", detail);
                }
                let is_test = |agent: &AgentId| self.is_test_agent(*agent);
                if *lifetime == Lifetime::Call
                    && call.is_none()
                    && parent.is_some_and(|parent| !is_test(&parent))
                {
                    wrong(
                        "call",
                        "it belongs to a call, and its agent spawned it outside one".into(),
                    );
                }
            }
            What::Resuming { instructions, prompt, parent, lifetime, call, .. } => {
                let earlier: Vec<_> = of(&self.w.records, life.agent)
                    .filter(|record| record.append < life.from)
                    .collect();
                let newest = earlier.last().map(|record| record.seq);
                let lineage = match parent {
                    Some(_) => self.ancestors_under(*parent),
                    None => self.lineage(life.agent).unwrap_or_default(),
                };
                let tool_use = tool_use_of(*call);
                if !spawned.resumed
                    || spawned.lifetime != Some(*lifetime)
                    || spawned.tool_use != tool_use
                    || spawned.after != newest && !self.shared.contains(&life.agent)
                    || spawned.lineage.ancestors() != lineage
                {
                    let detail = format!(
                        "{spawned:?}, after {newest:?}, asked for with {lifetime:?} by tool use \
                         {tool_use:?}"
                    );
                    wrong("resumed", detail);
                }
                if self.shared.contains(&life.agent)
                    || !life.kept
                    || append.kept.is_some_and(|(_, kept)| kept < append.events.len())
                {
                    return;
                }
                let before = replay(earlier);
                let after = replay(self.records_to(life.agent, life.from));
                let kept = self.kept_parked(life.agent, life.from - 1);
                let first = after.history.first().filter(|first| first.role == Role::System);
                if let Some(instructions) = instructions.as_ref().filter(|_| !kept.is_empty()) {
                    if let Some(detail) = self.instructs_later(life, instructions) {
                        wrong("instructions", detail);
                    }
                } else if instructions.is_some() && first.map(|first| first.text()) != *instructions
                {
                    let detail = format!("resumed with {instructions:?}, it starts with {first:?}");
                    wrong("instructions", detail);
                }
                let repairs = rules::check(&before.history).1 > kept.len();
                // Into an empty history they go as its first message.
                let leads = instructions.is_some() && before.history.is_empty();
                let last = history.last().map(|last| last.text());
                if prompt.is_some() && last != *prompt
                    || history.len()
                        != usize::from(prompt.is_some()) + usize::from(repairs) + usize::from(leads)
                {
                    let detail =
                        format!("resumed with {prompt:?}, it appends {:?}", texts(&history));
                    wrong("prompt", detail);
                }
                let first = before.history.first().filter(|first| first.role == Role::System);
                let changes = !leads
                    && kept.is_empty()
                    && instructions.is_some()
                    && first.map(|first| first.text()) != *instructions;
                let checkpoints = append
                    .events
                    .iter()
                    .any(|event| matches!(&**event, Event::ContextCheckpoint(_)));
                if checkpoints != changes {
                    let detail = format!(
                        "resumed with {instructions:?}, its history starting with {first:?}, it \
                         writes a checkpoint: {checkpoints}"
                    );
                    wrong("checkpoint", detail);
                }
                if let Some(What::PolicyStarted { state, .. }) =
                    life.started.map(|started| &self.w.seen[started].what)
                {
                    let restored = state.history.len() - usize::from(prompt.is_some());
                    if state.restored != restored {
                        let detail = format!(
                            "resumed with {prompt:?}, {} of its {} messages count as restored",
                            state.restored,
                            state.history.len()
                        );
                        wrong("restored", detail);
                    }
                }
                self.recovered(life, &before.history, &kept, found);
            }
            _ => {}
        }
    }

    /// Nothing is written of an agent whose resume failed until another start, or an abandon of it,
    /// and only the finish of one whose spawn did.
    fn writes_nothing_after_refusal(&self, append: &Append, found: &mut Found) {
        let Some(spawned) = append.starts().filter(|_| append.failed()) else { return };
        if self.shared.contains(&append.agent) {
            return;
        }
        let next = self.appends.range(append.seen + 1..).map(|(_, next)| next).find(|next| {
            (next.agent, next.phase, next.runtime) == (append.agent, append.phase, append.runtime)
        });
        if let Some(next) = next
            && next.starts().is_none()
            && !next.abandons()
            && (spawned.resumed || !next.finishes())
        {
            let detail = format!(
                "{}: append #{} follows its start #{}, which failed",
                self.name(append.agent),
                next.seen,
                append.seen
            );
            found.push(("start", "writes-after-refusal", detail));
        }
    }

    /// The records of `agent` up to those of the append seen at `append`.
    pub(super) fn records_to(
        &self,
        agent: AgentId,
        append: usize,
    ) -> impl Iterator<Item = &crate::world::Stored> {
        of(&self.w.records, agent).filter(move |record| record.append <= append)
    }

    /// The ancestors `agent` was first spawned with, as the journal has them.
    fn lineage(&self, agent: AgentId) -> Option<Vec<AgentId>> {
        self.appends
            .values()
            .filter(|append| append.agent == agent && append.kept.is_some_and(|(_, kept)| kept > 0))
            .find_map(|append| append.starts().map(|spawned| spawned.lineage.ancestors().to_vec()))
    }

    /// The ancestors of a sub-agent of `parent`, or of a root agent.
    fn ancestors_under(&self, parent: Option<AgentId>) -> Vec<AgentId> {
        let above = parent.and_then(|parent| self.lineage(parent)).unwrap_or_default();
        parent.into_iter().chain(above).collect()
    }

    /// Whether `agent` is journaled as another's sub-agent than `parent`'s, or as a root agent.
    fn is_anothers(&self, agent: AgentId, parent: AgentId) -> bool {
        self.lineage(agent).is_some_and(|lineage| lineage != self.ancestors_under(Some(parent)))
    }

    /// An agent runs once at a time in a runtime.
    fn runs_alone(&self, life: &Life, found: &mut Found) {
        let Some(started) = life.started else { return };
        let earlier = self.lives.iter().find(|other| {
            (other.agent, other.phase, other.runtime) == (life.agent, life.phase, life.runtime)
                && other.from < life.from
                && other.started.is_some()
                && other.ended.is_none_or(|ended| ended > started)
        });
        if let Some(earlier) = earlier {
            let detail = format!(
                "{} runs from #{started} on, and its policy started at #{} still ran",
                self.name(life.agent),
                earlier.started.unwrap_or_default()
            );
            found.push(("start", "runs-twice", detail));
        }
    }

    /// A spawn or resume returns as soon as the agent's policy runs. It and an abandon end at once
    /// when what they belong to is stopped.
    fn late_starts(&self, found: &mut Found) {
        for (asked, what) in self.between(0, self.w.seen.len()) {
            let (What::Spawning { runtime, parent, lifetime, .. }
            | What::Resuming { runtime, parent, lifetime, .. }) = what
            else {
                continue;
            };
            let runtime = *runtime;
            // Nothing but a shutdown ends a detached one.
            let parent = parent.filter(|_| *lifetime != Lifetime::Detached);
            let Some((returned, how)) = self.returned(asked) else { continue };
            if how == "dropped" || self.polled_late(asked, Some(returned)) {
                continue;
            }
            let phase = self.w.seen[asked].phase;
            // It may run in the other runtime too.
            let parent = self.lives.iter().rfind(|life| {
                Some(life.agent) == parent
                    && (life.runtime, life.phase) == (runtime, phase)
                    && life.from < asked
            });
            let stops = parent.map_or_else(Vec::new, |life| self.stops(life, returned));
            // One that began before that life may have stopped an earlier one of its agent.
            let from = parent.map_or(0, |life| life.from);
            // A shutdown with grace leaves a call that must finish its spawns.
            let kept = parent.is_some_and(|life| self.has_to_finish(life.agent, asked));
            let stop = stops
                .iter()
                .filter(|(begun, ..)| *begun > from)
                .filter(|(.., stop)| !(kept && matches!(stop, Stopping::Shutdown(1..))))
                .filter_map(|(_, done, _)| *done)
                .chain(self.shutting_down(runtime, phase).filter(|_| !kept))
                .find(|stop| *stop > asked && self.at(*stop) < self.at(returned));
            if let Some(stop) = stop {
                let detail =
                    format!("#{asked} returned at #{returned}, and was stopped at #{stop}");
                let agent = match what {
                    What::Resuming { agent, .. } => Some(*agent),
                    _ => None,
                };
                // Whether it waited for the end of an earlier start of its agent that failed.
                let waited = self.appends.range(..asked).any(|(_, append)| {
                    Some(append.agent) == agent
                        && append.finishes()
                        && append.done.is_some_and(|(done, _)| done > stop && done < returned)
                });
                let tag = if waited { "claim-outlasts-stop" } else { "outlasts-stop" };
                found.push(("start", tag, detail));
            }
        }
        for life in &self.lives {
            let Some((returned, "returned")) = life.started_by else { continue };
            let Some(started) = life.started else { continue };
            if self.at(returned) > self.at(started) && !self.polled_late(life.asked, Some(returned))
            {
                let detail = format!(
                    "{} ran from #{started} on, and #{} returned at #{returned}",
                    self.name(life.agent),
                    life.asked
                );
                found.push(("start", "late", detail));
            }
        }
    }

    /// The life of the agent that asked for the spawn or resume seen at `asked`, which may be over.
    fn spawner(&self, asked: usize) -> Option<&Life> {
        let place = self.place(asked)?;
        let parent = place.parent?;
        let mut lives = self.lives.iter();
        let ran = lives.find(|life| life.agent == parent && life.started == Some(place.run));
        ran.or_else(|| self.life_of(parent, asked))
    }

    /// A start is told how many agents live, itself included: at least those that surely do, and
    /// none whose finish a subscriber had been given.
    fn live_counts(&self, found: &mut Found) {
        let dropped = |seen: &Seen| matches!(seen.what, What::TestAgentDropped { .. });
        if !self.shared.is_empty() || self.w.seen.iter().any(dropped) {
            return;
        }
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Counted { runtime, live } = seen.what else { continue };
            let asked = self.between(0, i).filter(|(asked, what)| {
                matches!(what, What::Spawning { runtime: r, .. } | What::Resuming { runtime: r, .. }
                    if *r == runtime)
                    && self.w.seen[*asked].phase == seen.phase
            });
            let asked: Vec<usize> = asked.map(|(asked, _)| asked).collect();
            let is_open = |asked: &&usize| self.returned(**asked).is_none_or(|(at, _)| at > i);
            // It was told that by the time the first of these was asked for.
            let Some(from) = asked.iter().find(is_open).copied() else { continue };
            let may_live = |asked: &&usize| {
                let life = self.lives.iter().find(|life| life.asked == **asked);
                // One that fails once its agent is to be journaled leaves that to end.
                let label = match &self.w.seen[**asked].what {
                    What::Spawning { label, .. } => Some(label),
                    _ => None,
                };
                let ends = self.appends.values().any(|append| {
                    label.is_some_and(|label| *label == self.name(append.agent))
                        && append.done.is_none_or(|(done, _)| done > from)
                });
                // What stops it is told before the start is cleared away.
                let over = |at: usize| match &self.w.seen[at].what {
                    What::Spawned {
                        result: Outcome::Err(Error::Cancelled | Error::ShutDown),
                        ..
                    } => self.at(at) < self.at(from),
                    _ => at < from,
                };
                let failed = life.is_none()
                    && !ends
                    && matches!(self.returned(**asked), Some((at, "failed")) if over(at));
                let noticed = life.and_then(|life| self.noticed(life));
                !failed && noticed.is_none_or(|noticed| noticed > from)
            };
            let must_live = |life: &&Life| {
                (life.runtime, life.phase) == (runtime, seen.phase)
                    && life.started_by.is_some_and(|(at, how)| at < from && how == "returned")
                    && life.finish.is_none_or(|finish| finish > i)
            };
            // One that `Cx::call_agent` starts is seen to be asked for only after this.
            let runs = self.between(0, i).filter(|(run, what)| {
                let ended = |(_, what): (usize, &What)| matches!(what, What::CallAgentEnded { run: r, .. } if r == run);
                matches!(what, What::CallAgent { runtime: r, .. } if *r == runtime)
                    && self.w.seen[*run].phase == seen.phase
                    && !self.between(*run, i).any(ended)
            });
            let most = asked.iter().filter(may_live).count() + runs.count();
            let least = 1 + self.lives.iter().filter(must_live).count();
            if !(least..=most).contains(&live) {
                let detail = format!("#{i} is told that {live} live, of {least} to {most}");
                found.push(("start", "live-count", detail));
            }
        }
    }

    /// A spawn, resume or abandon that fails says why.
    fn refused_starts(&self, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let (asked, agent, runtime, error) = match &seen.what {
                What::Spawned { spawn, result: Outcome::Err(error) } => {
                    let What::Spawning { runtime, .. } = &self.w.seen[*spawn].what else {
                        continue;
                    };
                    let over = self.spawner(*spawn);
                    if over.is_some_and(|life| !self.is_sound(life)) {
                        continue;
                    }
                    (*spawn, None, *runtime, error)
                }
                What::Resumed { resume, result: Outcome::Err(error) } => {
                    let What::Resuming { runtime, agent, .. } = &self.w.seen[*resume].what else {
                        continue;
                    };
                    if self.spawner(*resume).is_some_and(|life| !self.is_sound(life)) {
                        continue;
                    }
                    (*resume, Some(*agent), *runtime, error)
                }
                What::Abandoned { agent, result: Outcome::Ok(()), .. } => {
                    self.abandoned(*agent, i, found);
                    continue;
                }
                What::Abandoned { abandon, agent, result: Outcome::Err(error) } => {
                    let What::Abandoning { runtime, .. } = self.w.seen[*abandon].what else {
                        continue;
                    };
                    (*abandon, Some(*agent), runtime, error)
                }
                _ => continue,
            };
            let journal = || {
                self.appends.range(asked..i).any(|(_, append)| append.failed())
                    || agent.is_some_and(|agent| self.fired(agent, Io::Load, &[], asked..i))
            };
            let cancelled = || {
                self.between(asked, i).any(|(_, what)| {
                    matches!(what, What::Stopping { runtime: r, stop: Stopping::Cancel(a) }
                        if (*r, Some(*a)) == (runtime, agent))
                })
            };
            let good = match error {
                Error::ShutDown => self.is_going_down(runtime, seen.phase, i),
                Error::Cancelled => match &self.w.seen[asked].what {
                    What::Spawning { parent: Some(_), lifetime, .. }
                    | What::Resuming { parent: Some(_), lifetime, .. } => {
                        cancelled()
                            || self.spawner(asked).is_none_or(|life| {
                                let stopped = self.cause_of(life).and_then(|(_, cause, _)| cause);
                                let down = self.shutting_down(runtime, seen.phase);
                                let over = self.call_over(life, i)
                                    || life.ended.is_some_and(|ended| ended < i);
                                let by = if over { asked } else { i };
                                // Of what stops an agent only the first counts, also for its
                                // spawns.
                                let of_agent = *lifetime == Lifetime::Agent && !over;
                                let shut_down = stopped == Some(CancelCause::ShutDown)
                                    && (of_agent
                                        || down.is_some_and(|down| self.at(down) < self.at(by)));
                                !shut_down && (self.may_stop(life, i) || over)
                            })
                    }
                    What::Resuming { .. } => cancelled(),
                    _ => false,
                },
                Error::AlreadyFinished(finished) => {
                    let is_open = |at| {
                        let records = self.records_at(*finished, at);
                        let is_start = |record: &&crate::world::Stored| match &*record.event {
                            Event::AgentSpawned(_) => Some(true),
                            Event::AgentFinished(_) => Some(false),
                            _ => None,
                        };
                        records.iter().rev().find_map(is_start) == Some(true)
                    };
                    Some(*finished) == agent
                        && (self.shared.contains(finished) || !is_open(asked) || !is_open(i))
                }
                Error::Failed(why) => {
                    let label = match &self.w.seen[asked].what {
                        What::Spawning { label, .. } => Some(label.clone()),
                        _ => agent.map(|agent| self.name(agent)),
                    };
                    let plan = label.and_then(|label| self.entry_of(&label));
                    plan.and_then(|plan| plan.spawn_fails).is_some_and(|e| *why == elsewhere(e))
                }
                Error::Journal(_) => {
                    journal() || agent.is_some_and(|agent| self.shared.contains(&agent))
                }
                Error::InvalidSpawn(_) => match &self.w.seen[asked].what {
                    What::Spawning { lifetime, call, parent, seed, into, .. } => {
                        *lifetime == Lifetime::Call
                            && call.is_none()
                            && parent.is_some_and(|parent| !self.is_test_agent(parent))
                            || into.is_some_and(|into| self.may_refuse_inbox(into, asked, i))
                            || rules::check(seed).0.is_some()
                            || seed.iter().any(|message| rules::is_too_deep(message))
                    }
                    // It cannot follow a call that was open when the journal was read.
                    What::Resuming { agent, prompt, parent, lifetime, call, .. } => {
                        // Another runtime's write that is under way is not read yet.
                        let writes = self.appends.range(..asked).filter(|(_, append)| {
                            append.agent == *agent
                                && append.done.is_none_or(|(done, _)| done > asked)
                        });
                        let from = writes.map(|(at, _)| at.saturating_sub(1)).min();
                        let misplaced = parent.is_some_and(|parent| {
                            let of_policy = *lifetime == Lifetime::Call && call.is_none();
                            of_policy && !self.is_test_agent(parent)
                                || self.is_anothers(*agent, parent)
                        });
                        misplaced
                            || prompt.is_some()
                                && (from.unwrap_or(asked)..=i)
                                    .any(|at| !self.kept_parked(*agent, at).is_empty())
                    }
                    _ => false,
                },
                Error::DuplicateAgent(duplicate) => {
                    Some(*duplicate) == agent && self.is_registered(*duplicate, runtime, asked, i)
                }
                Error::StaleResume(stale) => {
                    Some(*stale) == agent
                        && (self.shared.contains(stale)
                            || self.appends.range(asked..i).any(|(_, a)| a.agent == *stale))
                }
                Error::NotJournaled(id) => {
                    // An append that was still under way may not have been there to load.
                    let journaled = |append: &Append| {
                        append.agent == *id
                            && append.done.is_some_and(|(done, _)| done < asked)
                            && append.kept.is_some_and(|(_, kept)| kept > 0)
                    };
                    Some(*id) == agent && !self.appends.values().any(journaled)
                }
                _ => false,
            };
            if !good {
                let detail = format!("#{asked} failed at #{i}, and nothing explains `{error}`");
                let shut_down = Error::Journal(Error::ShutDown.to_string()).to_string();
                let tag = match error.to_string() == shut_down {
                    true => "shutdown-as-journal-error",
                    false => "refused",
                };
                found.push(("start", tag, detail));
            }
        }
    }

    /// A sub-agent that belongs to a test agent is stopped with its last `Cx`.
    fn test_agents(&self, found: &mut Found) {
        for (dropped, what) in self.between(0, self.w.seen.len()) {
            let What::TestAgentDropped { agent, last: true } = what else { continue };
            let gone = self.gone(dropped);
            if gone == usize::MAX {
                continue;
            }
            let left = self.sound().find(|life| {
                let ran_on = life.ended.is_some_and(|ended| self.at(ended) > self.at(gone));
                let stopped = self.cause_of(life).is_some_and(|(_, cause, _)| {
                    cause.is_some_and(|cause| cause != CancelCause::ShutDown)
                });
                let mine = life.parent == Some(*agent)
                    && life.lifetime != Lifetime::Detached
                    && life.asked < dropped
                    && life.finish.is_some();
                let down = self.is_going_down(life.runtime, life.phase, gone);
                mine && ran_on && !stopped && !down
            });
            if let Some(life) = left {
                let detail = format!(
                    "{} runs on after #{gone}, where its test agent was gone",
                    self.name(life.agent)
                );
                found.push(("sub-agent-outlives-agent", "test", detail));
            }
        }
    }

    /// Whether the spawn seen at `asked`, which failed at `at`, may have found the reservation
    /// `into` taken: by another spawn, or in the other runtime. One that was invalid took nothing.
    fn may_refuse_inbox(&self, into: AgentId, asked: usize, at: usize) -> bool {
        let What::Spawning { runtime: by, .. } = self.w.seen[asked].what else { return false };
        self.between(0, at).any(|(i, what)| match what {
            What::Spawning { runtime, into: Some(other), .. } if *other == into => {
                let took_nothing = |(returned, _): (usize, &str)| {
                    returned < asked
                        && matches!(
                            &self.w.seen[returned].what,
                            What::Spawned { result: Outcome::Err(Error::InvalidSpawn(_)), .. }
                        )
                };
                i != asked && !self.returned(i).is_some_and(took_nothing) || *runtime != by
            }
            What::Reserved { runtime, inbox } => *inbox == into && *runtime != by,
            _ => false,
        })
    }

    /// Where a subscriber of its runtime was first given the finish of `life`.
    fn noticed(&self, life: &Life) -> Option<usize> {
        let finish = &self.appends[&life.finish?];
        let is_it = |event: &Arc<Event>| {
            matches!(&**event, Event::AgentFinished(_))
                && finish.events.iter().any(|of| Arc::ptr_eq(of, event))
        };
        self.between(finish.seen, self.w.seen.len()).find_map(|(i, what)| match what {
            What::Received { event, .. } | What::Noticed { event, .. } => is_it(event).then_some(i),
            _ => None,
        })
    }

    /// Whether something in `runtime` may have held the id of `agent` between `from` and `to`: a
    /// run of it, or an earlier attempt to start or abandon it. Nothing before its last finish
    /// that a subscriber was given by then does, nor a resume that was dropped with no write, as
    /// far as one may show as late as the moment of `to`.
    fn is_registered(&self, agent: AgentId, runtime: usize, from: usize, to: usize) -> bool {
        let phase = self.w.seen[from].phase;
        let over = self.lives.iter().filter(|life| {
            (life.agent, life.runtime, life.phase) == (agent, runtime, phase)
                && self.noticed(life).is_some_and(|noticed| noticed < from)
        });
        let over = over.filter_map(|life| life.finish).max();
        let is_over = |at: usize| over.is_some_and(|over| at <= over);
        // A write that was asked for at the moment the process died may not have begun.
        let last = self.w.seen.iter().rposition(|seen| seen.phase == phase);
        let cut_short = matches!(self.ends.get(phase), Some(End::Crashed))
            && last.is_some_and(|last| self.at(last) == self.at(to));
        let given_up = |asked: usize| {
            self.returned(asked).is_some_and(|(returned, how)| {
                how == "dropped"
                    && returned < from
                    && !cut_short
                    && !self.appends.range(asked..).any(|(at, append)| {
                        (append.agent, append.runtime) == (agent, runtime)
                            && self.at(*at) <= self.at(to)
                    })
            })
        };
        // The id is free when a start that failed returns. One that a stop ended may run on.
        let failed = |asked: usize| {
            self.returned(asked).is_some_and(|(at, how)| {
                let stopped = matches!(
                    &self.w.seen[at].what,
                    What::Spawned { result: Outcome::Err(Error::Cancelled | Error::ShutDown), .. }
                        | What::Resumed {
                            result: Outcome::Err(Error::Cancelled | Error::ShutDown),
                            ..
                        }
                );
                how == "failed" && at < from && !stopped
            })
        };
        let runs = self.lives.iter().any(|life| {
            (life.agent, life.runtime, life.phase) == (agent, runtime, phase)
                && life.asked < to
                && !failed(life.asked)
                && !is_over(life.from)
                && life.finish.and_then(|finish| self.appends[&finish].done).is_none_or(|(d, _)| {
                    // Its id is let go some time after that.
                    d > from || self.at(d) == self.at(from)
                })
        });
        // `Cx::call_agent` claims the id before it is seen to start or resume the agent.
        let calls = self.between(0, to).any(|(run, what)| {
            let ended = |(_, what): (usize, &What)| matches!(what, What::CallAgentEnded { run: r, .. } if *r == run);
            matches!(what, What::CallAgent { runtime: r, id, .. } if (*id, *r) == (agent, runtime))
                && self.w.seen[run].phase == phase
                && !self.between(run, from).any(ended)
        });
        // Whoever asked for a write may have dropped the start it is part of.
        let writes = self.appends.range(..to).any(|(at, append)| {
            (append.agent, append.runtime, append.phase) == (agent, runtime, phase)
                && !is_over(*at)
                && !(append.starts().is_some() && self.asked(append).is_some_and(failed))
                && append.done.is_none_or(|(done, _)| done > from || self.at(done) == self.at(from))
        });
        let starting = self.between(0, to).any(|(i, what)| {
            let asks = match what {
                What::Resuming { agent: a, runtime: r, .. } => *a == agent && *r == runtime,
                What::Abandoning { agent: a, runtime: r } => *a == agent && *r == runtime,
                What::Spawning { label, .. } => *label == self.w.name(agent),
                _ => false,
            };
            // One that returned only after that finish may have waited for it.
            let waited = self.returned(i).is_none_or(|(returned, _)| !is_over(returned));
            asks && i != from
                && self.w.seen[i].phase == phase
                && (!is_over(i) || waited)
                && !given_up(i)
                && !failed(i)
                && self.returned(i).is_none_or(|(returned, _)| {
                    returned > from || self.at(returned) == self.at(from)
                })
        });
        runs || writes || starting || calls
    }

    /// Whoever cancels or interrupts an agent, or closes its inbox, is told whether it reached a
    /// running agent, and the list of agents holds those that run.
    pub(super) fn controls(&mut self) {
        let mut found = Found::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let (stop, ok, listed) = match &seen.what {
                What::Stopped { stop, ok } => (*stop, Some(*ok), None),
                What::Interrupted { stop, listed, .. } => (*stop, None, *listed),
                _ => continue,
            };
            let What::Stopping { runtime, stop: of } = &self.w.seen[stop].what else { continue };
            let (Stopping::Cancel(agent)
            | Stopping::Interrupt(agent, ..)
            | Stopping::CloseInbox(agent)) = of
            else {
                continue;
            };
            let name = self.name(*agent);
            if name == "clients" || self.is_test_agent(*agent) {
                continue;
            }
            let runs = self.lives.iter().any(|life| {
                (life.agent, life.runtime, life.phase) == (*agent, *runtime, seen.phase)
                    && life.started.is_some_and(|started| started < stop)
                    && life.ended.is_none_or(|ended| ended > i)
            });
            // A resume that is given up may hold the agent for the rest of that moment.
            let given_up = || {
                self.between(0, i).any(|(asked, what)| {
                    matches!(what, What::Resuming { agent: a, runtime: r, .. }
                        if (a, r) == (agent, runtime))
                        && self.returned(asked).is_some_and(|(returned, how)| {
                            how == "dropped" && self.at(returned) == self.at(stop)
                        })
                })
            };
            // An inbox that is only reserved can be closed, and nothing else.
            let reserved = || {
                matches!(of, Stopping::CloseInbox(_))
                    && self.between(0, stop).any(|(_, what)| {
                        matches!(what, What::Reserved { runtime: r, inbox }
                            if (inbox, r) == (agent, runtime))
                    })
            };
            let may_run =
                || self.is_registered(*agent, *runtime, stop, i) || given_up() || reserved();
            let noted = match of {
                Stopping::Interrupt(_, Some(note), _) => {
                    !note.tool_uses().is_empty() || rules::is_too_deep(note)
                }
                _ => false,
            };
            // Whether an interrupt names a delivery that its agent's inbox took, if that is known.
            let named = match of {
                Stopping::Interrupt(_, _, Some(of)) => {
                    self.has_accepted(*agent, *runtime, *of, stop, i)
                }
                _ => Some(true),
            };
            let tag = match (ok, listed) {
                (Some(true), _) if noted => "takes-a-bad-note",
                (Some(false), _) if noted => continue,
                (Some(false), _) if named != Some(true) => continue,
                (Some(true), _) if named == Some(false) => "takes-an-unknown-delivery",
                (Some(false), _) if runs => "refused",
                (Some(true), _) if !may_run() => "accepted",
                (_, Some(false)) if runs => "unlisted",
                (_, Some(true)) if !may_run() => "listed",
                _ => continue,
            };
            let detail = format!("{of:?} at #{stop} was {tag}, and {name} runs: {runs}");
            found.push(("control", tag, detail));
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// Whether the inbox `agent` has from `stop` to `at` had accepted the delivery `of`, if that
    /// is sure.
    fn has_accepted(
        &self,
        agent: AgentId,
        runtime: usize,
        of: DeliveryId,
        stop: usize,
        at: usize,
    ) -> Option<bool> {
        let life = self.life_of(agent, stop).filter(|life| {
            life.runtime == runtime
                && life.started.is_some_and(|started| started < stop)
                && life.ended.is_none_or(|ended| ended > at)
                && self.is_sound(life)
        })?;
        let from = self.has_inbox_from(life);
        let to_it = |token: &str| {
            self.between(from, at).any(|(_, what)| {
                matches!(what, What::Sending { token: t, to, runtime: r, .. }
                    | What::Requesting { token: t, to, runtime: r, .. }
                    if t == token && (*to, *r) == (agent, runtime))
            })
        };
        let took = self.between(from, at).any(|(_, what)| match what {
            What::Sent { token, id } => *id == Some(of) && to_it(token),
            What::Took { agent: a, id, .. } => *a == agent && *id == of,
            _ => false,
        });
        // The id of one that is still being sent, or of a request, is not seen until it is taken.
        let unseen = self.between(life.asked, at).any(|(_, what)| match what {
            What::Requesting { to, .. } => *to == agent,
            What::Sending { token, to, .. } => {
                *to == agent
                    && !self
                        .between(from, at)
                        .any(|(_, what)| matches!(what, What::Sent { token: t, .. } if t == token))
            }
            _ => false,
        });
        match took {
            true => Some(true),
            false if unseen => None,
            false => Some(false),
        }
    }

    /// Instructions that a resume could not put before calls it left open lead the first request.
    fn instructs_later(&self, life: &Life, instructions: &str) -> Option<String> {
        let end = life.ended.unwrap_or(life.to).max(life.from);
        let first = self.between(life.from, end).find_map(|(i, what)| match what {
            What::ModelCall { agent, messages, .. } if *agent == life.agent => {
                Some((i, messages.first()))
            }
            _ => None,
        });
        let (at, first) = first?;
        let good = first.is_some_and(|m| m.role == Role::System && m.text() == instructions);
        (!good).then(|| {
            format!("resumed with {instructions:?}, its request at #{at} starts with {first:?}")
        })
    }

    /// Only an agent that is open in the journal and does not run is abandoned.
    fn abandoned(&self, agent: AgentId, at: usize, found: &mut Found) {
        if self.shared.contains(&agent) {
            return;
        }
        let ended = self
            .appends
            .range(..at)
            .rfind(|(_, append)| append.agent == agent && append.abandons());
        let name = self.name(agent);
        let Some((&append, _)) = ended else {
            let detail = format!("{name} was abandoned at #{at}, and nothing journaled that");
            found.push(("abandon", "", detail));
            return;
        };
        let before = of(&self.w.records, agent).filter(|record| record.append < append);
        let open = before
            .filter_map(|record| match &*record.event {
                Event::AgentSpawned(_) => Some(true),
                Event::AgentFinished(_) => Some(false),
                _ => None,
            })
            .last();
        let runs = self.life_of(agent, append).is_some_and(|life| {
            life.started.is_some_and(|started| started < append)
                && life.ended.is_none_or(|ended| ended > append)
        });
        if open != Some(true) || runs {
            let detail =
                format!("{name} was abandoned at #{append}, open: {open:?}, running: {runs}");
            found.push(("abandon", "", detail));
        }
    }

    /// A shutdown closes every endpoint and ends every subscription. When it returns every agent
    /// has finished, and none starts any more.
    fn shutdowns(&self, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Quiet { runtime, unfinished, journal, .. } = seen.what else { continue };
            if journal && unfinished == 0 {
                let detail = format!("runtime {runtime} is down, and still holds its journal");
                found.push(("shutdown", "holds-journal", detail));
            }
            let mut before = self.w.seen[..i].iter().filter(|s| s.phase == seen.phase);
            let closed = before
                .clone()
                .any(|s| matches!(s.what, What::EndpointClosed { runtime: r } if r == runtime));
            let ended = before
                .any(|s| matches!(s.what, What::SubscriptionEnded { runtime: r } if r == runtime));
            if !closed || !ended {
                let detail = format!(
                    "runtime {runtime} is down, its endpoint closed: {closed}, its subscription \
                     ended: {ended}"
                );
                found.push(("shutdown", "leaves-open", detail));
            }
        }
        for (i, what) in self.between(0, self.w.seen.len()) {
            let What::Stopping { runtime, stop: Stopping::Shutdown(_) } = what else { continue };
            let Some(returned) = self.stopped_at(i) else { continue };
            let phase = self.w.seen[i].phase;
            let mine = |life: &&Life| (life.phase, life.runtime) == (phase, *runtime);
            let left = self.lives.iter().filter(mine).find(|life| {
                let done = life.finish.and_then(|finish| self.appends[&finish].done);
                life.started.is_some() && done.is_none_or(|(done, _)| done > returned)
            });
            if let Some(life) = left {
                let detail = format!(
                    "the shutdown at #{i} returned at #{returned} before {} finished",
                    self.name(life.agent)
                );
                found.push(("shutdown", "early", detail));
            }
            // It waits for the writes that were asked for, and none follow it.
            // A test agent may be asked for one once the harness is shut down.
            let asked =
                |(at, append): &(&usize, &Append)| !self.is_test_agent(append.agent) || **at < i;
            let mut appends = self.appends.iter().filter(asked);
            let later = appends.find(|(at, append)| {
                (append.phase, append.runtime) == (phase, *runtime)
                    && (**at > returned || append.done.is_none_or(|(done, _)| done > returned))
            });
            if let Some((at, append)) = later {
                let detail = format!(
                    "append #{at} of {} ends after the shutdown that returned at #{returned}",
                    self.name(append.agent)
                );
                found.push(("shutdown", "append", detail));
            }
        }
    }
}
