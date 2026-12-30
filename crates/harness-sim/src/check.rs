//! The good-state checks: what must hold of any run, whatever went wrong in it. They read what was
//! seen and the journal, and know nothing of how the runtime works.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use harness_core::AgentId;
use harness_core::CancelCause;
use harness_core::Error;
use harness_core::Event;
use harness_core::Lifetime;
use harness_core::Message;
use harness_core::Role;
use harness_core::StopReason;
use serde::Deserialize;
use serde::Serialize;

use crate::plan::Fault;
use crate::plan::Io;
use crate::plan::Micros;
use crate::plan::Plan;
use crate::plan::PolicyPlan;
use crate::policy::REFUSED_PUSH;
use crate::policy::WAIT;
use crate::rules;
use crate::run::Probe;
use crate::sched::End;
use crate::world::Live;
use crate::world::Outcome;
use crate::world::Seen;
use crate::world::State;
use crate::world::Stopping;
use crate::world::Stored;
use crate::world::What;
use crate::world::event;
use crate::world::message;

/// A broken promise.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Violation {
    /// Which check failed, then after a `/` what was special about the case, such as how the
    /// agent's history was already broken.
    pub kind: String,
    pub detail: String,
}

/// How a message came into a history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Seed,
    Reply,
    Note,
    Result,
    Push,
    Checkpoint,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Seed => "seed",
            Source::Reply => "reply",
            Source::Note => "note",
            Source::Result => "result",
            Source::Push => "push",
            Source::Checkpoint => "checkpoint",
        }
    }
}

/// An agent's state as its records say.
#[derive(Clone, Default)]
struct Replayed {
    history: Vec<Arc<Message>>,
    sources: Vec<Source>,
    turn: u32,
    last: Option<(StopReason, bool)>,
    interrupted: bool,
    /// The first rule its history ever broke, and how that message came in.
    broken: Option<String>,
}

fn replay<'a>(records: impl IntoIterator<Item = &'a Stored>) -> Replayed {
    let records: Vec<&Stored> = records.into_iter().collect();
    let mut state = Replayed::default();
    let mut spawned_in = None;
    for (i, record) in records.iter().enumerate() {
        match &*record.event {
            Event::AgentSpawned(_) => spawned_in = Some(record.append),
            Event::MessageAppended(appended) => {
                let message = &appended.message;
                let noted = records.get(i + 1).is_some_and(|next| {
                    next.append == record.append
                        && matches!(&*next.event, Event::AgentInterrupted(i) if i.note)
                });
                // An append can keep a note and not the record that it is one.
                let noted = noted
                    || message.role == Role::User
                        && message.content.iter().any(|b| b.as_tool_use().is_some());
                let known = message.content.iter().filter_map(|b| b.as_tool_result());
                let source = match message.role {
                    _ if spawned_in == Some(record.append) => Source::Seed,
                    _ if appended.stop.is_some() => Source::Reply,
                    Role::User if noted => Source::Note,
                    Role::Tool
                        if known.clone().count() > 0 && known.clone().all(|r| r.id != "orphan") =>
                    {
                        Source::Result
                    }
                    _ => Source::Push,
                };
                if appended.stop.is_some() && message.role != Role::Assistant {
                    state.broken.get_or_insert("reply-role/reply".into());
                }
                state.interrupted = false;
                if message.role == Role::Assistant {
                    state.turn += 1;
                }
                if let Some((_, ends)) = &mut state.last {
                    *ends = false;
                }
                if let Some(stop) = &appended.stop {
                    state.last = Some((stop.clone(), true));
                }
                state.history.push(message.clone());
                state.sources.push(source);
                state.see_broken();
            }
            Event::ContextCheckpoint(checkpoint) => {
                state.turn = checkpoint.turn;
                state.last = checkpoint.last_stop.clone().map(|stop| (stop, true));
                state.interrupted = checkpoint.interrupted;
                state.history = checkpoint.messages.clone();
                state.sources = vec![Source::Checkpoint; state.history.len()];
                state.see_broken();
                let assistants = state.history.iter().filter(|m| m.role == Role::Assistant).count();
                if assistants > state.turn as usize || rules::check(&state.history).1 > 0 {
                    state.broken.get_or_insert("open-or-overcounted/checkpoint".into());
                }
            }
            Event::AgentInterrupted(_) => state.interrupted = true,
            _ => {}
        }
    }
    state
}

impl Replayed {
    fn see_broken(&mut self) {
        if self.broken.is_some() {
            return;
        }
        if let (Some((at, breach)), _) = rules::check(&self.history) {
            // A message before the results of a call is the fault of whoever left the call open.
            let source = match (breach, at.checked_sub(1)) {
                (rules::Breach::BeforeResults, Some(before)) => self.sources[before],
                _ => self.sources[at],
            };
            self.broken = Some(format!("{}/{}", breach.name(), source.name()));
        }
    }
}

fn texts(history: &[Arc<Message>]) -> Vec<String> {
    history.iter().map(|m| message(m)).collect()
}

/// One append and what came of it.
struct Append {
    seen: usize,
    phase: usize,
    runtime: usize,
    agent: AgentId,
    events: Vec<Arc<Event>>,
    /// Where it was seen to take effect, and how many events it kept.
    kept: Option<(usize, usize)>,
    /// Where it was seen to return, and whether it succeeded.
    done: Option<(usize, bool)>,
}

impl Append {
    fn starts(&self) -> Option<&harness_core::event::AgentSpawned> {
        self.events.iter().find_map(|e| match &**e {
            Event::AgentSpawned(spawned) => Some(spawned),
            _ => None,
        })
    }

    /// Whether it would have started an agent, and kept nothing: no life of the agent came of it.
    fn started_nothing(&self) -> bool {
        self.starts().is_some() && self.failed() && self.kept.is_some_and(|(_, kept)| kept == 0)
    }

    fn finishes(&self) -> bool {
        self.events.iter().any(|e| matches!(&**e, Event::AgentFinished(_)))
    }

    /// Whether it finishes an agent that nothing runs.
    fn abandons(&self) -> bool {
        self.events.iter().any(|e| {
            matches!(&**e, Event::AgentFinished(finished)
                if finished.error.as_ref().is_some_and(|e| e.starts_with("abandoned:")))
        })
    }

    fn failed(&self) -> bool {
        matches!(self.done, Some((_, false)))
    }
}

/// One life of an agent, from the append of its `AgentSpawned`.
struct Life {
    phase: usize,
    runtime: usize,
    agent: AgentId,
    /// Where the spawn or resume that started it was seen.
    asked: usize,
    /// Where the append of its `AgentSpawned` was seen.
    from: usize,
    /// Where the next life began, or the process ended.
    to: usize,
    /// Its `AgentSpawned` is in the journal.
    kept: bool,
    resumed: bool,
    parent: Option<AgentId>,
    lifetime: Lifetime,
    /// The policy's start and end.
    started: Option<usize>,
    ended: Option<usize>,
    /// The append of its `AgentFinished`, unless an abandon made it: only an agent that was left
    /// open can be abandoned.
    finish: Option<usize>,
    /// Its first append that failed.
    failure: Option<usize>,
    /// Where its policy dropped a session call.
    dropped: Option<usize>,
    /// How that spawn or resume ended, and where.
    started_by: Option<(usize, &'static str)>,
}

struct Checker<'a> {
    plan: &'a Plan,
    w: &'a State,
    ends: &'a [End],
    appends: BTreeMap<usize, Append>,
    lives: Vec<Life>,
    replayed: BTreeMap<AgentId, Replayed>,
    /// Agents that ran in two runtimes at once, which core does not promise to survive.
    shared: BTreeSet<AgentId>,
    found: Vec<Violation>,
}

/// Whether `agent` has finished, is about to, or has not started in `runtime`, as far as a
/// subscriber can know: a run has started once its `AgentSpawned` was received.
pub fn is_ending(w: &State, agent: AgentId, runtime: usize) -> bool {
    let mut ending = false;
    let mut starting = None;
    for seen in w.seen.iter().filter(|s| s.phase == w.phase) {
        match &seen.what {
            What::Append { runtime: r, agent: a, events } if *a == agent && *r == runtime => {
                let start = events.iter().find(|e| matches!(&***e, Event::AgentSpawned(_)));
                ending = start.is_some()
                    || events.iter().any(|e| matches!(&**e, Event::AgentFinished(_)));
                starting = start;
            }
            What::Appended { append, ok: false } => {
                if let What::Append { agent: a, .. } = &w.seen[*append].what {
                    ending |= *a == agent;
                }
            }
            What::Received { event, .. } => {
                if starting.is_some_and(|start| Arc::ptr_eq(start, event)) {
                    ending = false;
                }
            }
            What::PolicyEnded { agent: a, .. } if *a == agent => ending = true,
            _ => {}
        }
    }
    ending
}

/// Every promise the run broke, at most one of each kind.
pub fn all(
    plan: &Plan,
    w: &State,
    ends: &[End],
    panics: &[String],
    probes: &[Probe],
) -> Vec<Violation> {
    let mut checker = Checker {
        plan,
        w,
        ends,
        appends: appends(&w.seen),
        lives: Vec::new(),
        replayed: BTreeMap::new(),
        shared: BTreeSet::new(),
        found: Vec::new(),
    };
    for agent in w.agents() {
        checker.replayed.insert(agent, replay(of(&w.records, agent)));
    }
    checker.lives = checker.find_lives();
    checker.find_shared();
    checker.histories();
    checker.writes();
    checker.finishes();
    checker.live_states();
    checker.replacements();
    checker.model_calls();
    checker.causes();
    checker.errors();
    checker.interrupts();
    checker.requests();
    checker.tools();
    checker.sub_agents();
    checker.subscriptions();
    checker.usage();
    checker.endings(panics);
    checker.probes(probes);
    let mut kinds = BTreeSet::new();
    checker.found.retain(|v| kinds.insert(v.kind.clone()));
    for violation in &mut checker.found {
        violation.detail = w.with_names(std::mem::take(&mut violation.detail));
    }
    checker.found
}

fn of(records: &[Stored], agent: AgentId) -> impl Iterator<Item = &Stored> {
    records.iter().filter(move |r| r.event.agent() == Some(agent))
}

fn appends(seen: &[Seen]) -> BTreeMap<usize, Append> {
    let mut appends = BTreeMap::new();
    for (i, s) in seen.iter().enumerate() {
        match &s.what {
            What::Append { runtime, agent, events } => {
                let append = Append {
                    seen: i,
                    phase: s.phase,
                    runtime: *runtime,
                    agent: *agent,
                    events: events.clone(),
                    kept: None,
                    done: None,
                };
                appends.insert(i, append);
            }
            What::Kept { append, kept } => {
                if let Some(append) = appends.get_mut(append) {
                    append.kept = Some((i, *kept));
                }
            }
            What::Appended { append, ok } => {
                if let Some(append) = appends.get_mut(append) {
                    append.done = Some((i, *ok));
                }
            }
            _ => {}
        }
    }
    appends
}

impl Checker<'_> {
    fn broke(&mut self, check: &'static str, tag: impl Into<String>, detail: String) {
        let tag = tag.into();
        let kind = if tag.is_empty() { check.into() } else { format!("{check}/{tag}") };
        self.found.push(Violation { kind, detail });
    }

    fn name(&self, agent: AgentId) -> String {
        self.w.name(agent)
    }

    /// The rule `agent`'s history broke first, if it broke one.
    fn broken(&self, agent: AgentId) -> Option<String> {
        self.replayed.get(&agent).and_then(|r| r.broken.clone())
    }

    /// How `agent`'s history broke, or else that a start of it was dropped.
    fn tag(&self, agent: AgentId) -> String {
        let dropped = || if self.dropped_start(agent) { "dropped-start" } else { "" };
        self.broken(agent).unwrap_or_else(|| dropped().into())
    }

    /// That a start of `agent` was dropped, whose write may land at any time, or else how its
    /// history broke.
    fn write_tag(&self, agent: AgentId) -> String {
        if self.dropped_start(agent) { "dropped-start".into() } else { self.tag(agent) }
    }

    /// Whether a spawn, resume or abandon of `agent` was dropped.
    fn dropped_start(&self, agent: AgentId) -> bool {
        self.lives.iter().any(|life| {
            life.agent == agent && life.started_by.is_some_and(|(_, how)| how == "dropped")
        }) || self.w.seen.iter().any(|seen| {
            matches!(&seen.what, What::Abandoned { agent: a, result: Outcome::Dropped } if *a == agent)
        })
    }

    fn at(&self, seen: usize) -> Micros {
        self.w.seen[seen].at
    }

    /// Everything seen from `from` up to `to`.
    fn between(&self, from: usize, to: usize) -> impl Iterator<Item = (usize, &What)> {
        self.w.seen[from..to].iter().enumerate().map(move |(i, s)| (from + i, &s.what))
    }

    fn end_of(&self, phase: usize) -> usize {
        self.w.seen.iter().rposition(|s| s.phase == phase).map_or(0, |i| i + 1)
    }

    fn find_lives(&self) -> Vec<Life> {
        let mut lives: Vec<Life> = Vec::new();
        for (&from, append) in &self.appends {
            let Some(spawned) = append.starts() else { continue };
            let kept = append.kept.is_some_and(|(_, kept)| kept > 0);
            if append.started_nothing() {
                continue;
            }
            for life in lives.iter_mut().rev() {
                if life.agent == append.agent && life.phase == append.phase && life.to > from {
                    life.to = from;
                    break;
                }
            }
            let resumed = spawned.resumed;
            let asked = self.asked(append);
            lives.push(Life {
                asked: asked.unwrap_or(from),
                phase: append.phase,
                runtime: append.runtime,
                agent: append.agent,
                from,
                to: self.end_of(append.phase),
                kept,
                resumed,
                parent: if resumed { None } else { spawned.lineage.parent() },
                lifetime: match spawned.lifetime {
                    Some(lifetime) if !resumed => lifetime,
                    _ => Lifetime::Detached,
                },
                started: None,
                ended: None,
                finish: None,
                failure: None,
                dropped: None,
                started_by: asked.and_then(|asked| self.returned(asked)),
            });
        }
        for life in &mut lives {
            self.fill(life);
        }
        lives
    }

    /// Where the spawn or resume that made `append` was seen.
    fn asked(&self, append: &Append) -> Option<usize> {
        let name = self.w.name(append.agent);
        let call = self.between(0, append.seen).filter(|(_, what)| match what {
            What::Spawning { label, .. } => *label == name,
            What::Resuming { runtime, agent } => {
                *runtime == append.runtime && *agent == append.agent
            }
            _ => false,
        });
        Some(call.last()?.0)
    }

    /// How the spawn or resume seen at `call` ended, and where.
    fn returned(&self, call: usize) -> Option<(usize, &'static str)> {
        self.between(call, self.w.seen.len()).find_map(|(i, what)| match what {
            What::Spawned { spawn, result } if *spawn == call => Some((i, how(result))),
            What::Resumed { resume, result } if *resume == call => Some((i, how(result))),
            _ => None,
        })
    }

    fn fill(&self, life: &mut Life) {
        for (i, what) in self.between(life.from, life.to) {
            match what {
                What::PolicyStarted { runtime, agent, .. }
                    if *agent == life.agent && *runtime == life.runtime =>
                {
                    life.started.get_or_insert(i);
                }
                What::SessionDropped { agent, .. } if *agent == life.agent => {
                    life.dropped.get_or_insert(i);
                }
                _ => {}
            }
        }
        // A life another one overtook, as when a refused resume wrote to a running agent, ends
        // where its policy does.
        if let Some(started) = life.started {
            let end = self.end_of(life.phase);
            life.ended = self.between(started, end).find_map(|(i, what)| match what {
                What::PolicyEnded { runtime, agent, .. } => {
                    (*agent == life.agent && *runtime == life.runtime).then_some(i)
                }
                _ => None,
            });
        }
        let end = life.ended.map_or(life.to, |ended| life.to.max(ended + 1));
        let end = if life.started.is_some() { self.next_life(life).unwrap_or(end) } else { end };
        for (&i, append) in self.appends.range(life.from..end.max(life.from)) {
            if append.agent != life.agent
                || append.runtime != life.runtime
                || append.started_nothing()
            {
                continue;
            }
            if append.failed() {
                life.failure.get_or_insert(i);
            }
            if append.finishes() && !append.abandons() && life.finish.is_none() {
                life.finish = Some(i);
            }
        }
        life.to = end;
    }

    /// Where the same runtime next starts the life's agent, or its process ends.
    fn next_life(&self, life: &Life) -> Option<usize> {
        let next = self.appends.range(life.from + 1..).find(|(_, append)| {
            append.phase == life.phase
                && append.agent == life.agent
                && append.runtime == life.runtime
                && append.starts().is_some()
                && !append.started_nothing()
        });
        Some(next.map_or(self.end_of(life.phase), |(i, _)| *i))
    }

    fn find_shared(&mut self) {
        let mut shared = BTreeSet::new();
        for a in &self.lives {
            for b in &self.lives {
                let both = a.agent == b.agent && a.phase == b.phase && a.runtime != b.runtime;
                let done = |finish: usize| self.appends[&finish].done.map_or(usize::MAX, |d| d.0);
                if both && a.from < b.from && a.finish.is_none_or(|finish| done(finish) > b.asked) {
                    shared.insert(a.agent);
                }
            }
            let end = a.finish.unwrap_or(a.to).max(a.from);
            let other = |(at, b): (&usize, &Append)| {
                let elsewhere = b.agent == a.agent && b.phase == a.phase && b.runtime != a.runtime;
                elsewhere && (*at < end || b.abandons())
            };
            if self.appends.range(a.from..).any(other) {
                shared.insert(a.agent);
            }
        }
        self.shared = shared;
    }

    /// The lives of agents that, like those they belong to, were never in two runtimes at once.
    fn sound(&self) -> impl Iterator<Item = &Life> {
        self.lives.iter().filter(|life| self.is_sound(life))
    }

    fn is_sound(&self, life: &Life) -> bool {
        !self.belonging_to(life).iter().any(|life| self.shared.contains(&life.agent))
    }

    /// The process that held `life` ended because its runtimes shut down.
    fn ended_well(&self, life: &Life) -> bool {
        self.ends.get(life.phase) == Some(&End::Done)
    }

    /// Whether what a history holds is what a history may hold.
    fn histories(&mut self) {
        for agent in self.w.agents() {
            if self.shared.contains(&agent) {
                continue;
            }
            if let Some(broken) = self.broken(agent) {
                let detail =
                    format!("{}'s journaled history breaks a rule: {broken}", self.name(agent));
                self.broke("history", broken, detail);
            }
        }
    }

    /// Whether `agent`'s records end in a run that has not finished, as of the end of `phase`.
    fn is_open(&self, agent: AgentId, phase: usize) -> bool {
        let records = of(&self.w.records, agent).filter(|r| r.phase <= phase);
        let starts = records.filter_map(|r| match &*r.event {
            Event::AgentSpawned(_) => Some(true),
            Event::AgentFinished(_) => Some(false),
            _ => None,
        });
        starts.last() == Some(true)
    }

    /// One write at a time, only the finish after one that failed, and nothing after the finish.
    fn writes(&mut self) {
        let mut found = Vec::new();
        let appends: Vec<&Append> = self.appends.values().collect();
        for (i, b) in appends.iter().enumerate() {
            if self.shared.contains(&b.agent) || b.started_nothing() {
                continue;
            }
            let same = |a: &&&Append| {
                a.phase == b.phase
                    && a.runtime == b.runtime
                    && a.agent == b.agent
                    && !a.started_nothing()
            };
            let mut before = appends[..i].iter().filter(same).rev();
            let tag = self.write_tag(b.agent);
            let name = self.name(b.agent);
            if let Some(a) = before.clone().find(|a| a.done.is_none_or(|(done, _)| done > b.seen)) {
                let detail =
                    format!("{name}: append #{} started before #{} returned", b.seen, a.seen);
                found.push(("concurrent-writes", tag.clone(), detail));
            }
            let starts = |a: &&&Append| a.starts().is_some();
            if !b.finishes() && b.starts().is_none() {
                let life: Vec<_> = {
                    let mut life = Vec::new();
                    for a in before.by_ref() {
                        life.push(a);
                        if starts(&a) {
                            break;
                        }
                    }
                    life
                };
                if let Some(a) = life.iter().find(|a| a.failed()) {
                    let detail =
                        format!("{name}: append #{} follows #{}, which failed", b.seen, a.seen);
                    found.push(("write-after-failure", tag, detail));
                }
            }
        }
        for agent in self.w.agents() {
            if self.shared.contains(&agent) {
                continue;
            }
            let records: Vec<&Stored> = of(&self.w.records, agent).collect();
            for pair in records.windows(2) {
                if matches!(&*pair[0].event, Event::AgentFinished(_))
                    && !matches!(&*pair[1].event, Event::AgentSpawned(_))
                    && !self.finished_while_running(agent)
                {
                    let detail = format!(
                        "{}: {} follows its finish",
                        self.name(agent),
                        event(&pair[1].event)
                    );
                    found.push(("after-finish", self.write_tag(agent), detail));
                }
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// Whether a runtime that did not run `agent` journaled it as finished while its policy ran in
    /// another.
    fn finished_while_running(&self, agent: AgentId) -> bool {
        let lives = || self.lives.iter().filter(move |life| life.agent == agent);
        lives().any(|refused| {
            let (Some(finish), None) = (refused.finish, refused.started) else { return false };
            lives().any(|life| {
                life.phase == refused.phase
                    && life.runtime != refused.runtime
                    && life.started.is_some_and(|started| started < finish)
                    && life.ended.is_none_or(|ended| ended > finish)
            })
        })
    }

    /// Every agent that journaled `AgentSpawned` is finished, unless its process died or its
    /// journal refused the finish.
    fn finishes(&mut self) {
        let mut found = Vec::new();
        for life in &self.lives {
            let name = self.name(life.agent);
            if self.finished_while_running(life.agent) {
                let detail = format!("{name} was journaled as finished while its policy ran");
                found.push(("finish-while-running", String::new(), detail));
            }
        }
        for life in self.sound().filter(|life| self.ended_well(life) && life.kept) {
            if life.finish.is_some() || !self.is_open(life.agent, life.phase) {
                continue;
            }
            // Had a resume's own append not been kept, another runtime could have resumed the
            // agent, so nothing follows one that failed. The probes check that it can be resumed.
            if life.resumed && life.failure == Some(life.from) {
                continue;
            }
            let how = life.started_by.map_or("never returned", |(_, how)| how);
            let what = if life.resumed { "resume" } else { "spawn" };
            let detail = format!(
                "{} is open in the journal, but its runtime shut down; its {what} {how}",
                self.name(life.agent)
            );
            // The append of a resume its caller dropped can come after a later one returned.
            let dropped = life.resumed
                && self.between(0, life.from).any(|(_, seen)| {
                    matches!(seen, What::Resumed { resume, result: Outcome::Dropped }
                    if matches!(&self.w.seen[*resume].what, What::Resuming { agent, .. }
                        if *agent == life.agent))
                });
            let how = if dropped { "dropped" } else { self.dropped_how(life, how) };
            found.push(("left-open", format!("{what}-{how}"), detail));
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// `how`, or, for a spawn dropped with the tool call it was part of, that.
    fn dropped_how(&self, life: &Life, how: &'static str) -> &'static str {
        let name = self.w.name(life.agent);
        let call = self.between(0, life.from).find_map(|(_, what)| match what {
            What::Spawning { label, call, .. } if *label == name => *call,
            _ => None,
        });
        let (Some(call), "dropped", Some((at, _))) = (call, how, life.started_by) else {
            return how;
        };
        let stopped = self.between(at, self.w.seen.len()).take(3).any(
            |(_, what)| matches!(what, What::ToolEnded { call: c, result: None, .. } if *c == call),
        );
        if stopped { "dropped-with-its-call" } else { how }
    }

    /// The records of `agent` an append had put in the journal by `at`.
    fn records_at(&self, agent: AgentId, at: usize) -> Vec<&Stored> {
        let kept = |r: &&Stored| {
            r.phase < self.w.seen[at].phase
                || self.appends.get(&r.append).and_then(|a| a.kept).is_some_and(|(k, _)| k < at)
        };
        of(&self.w.records, agent).filter(kept).collect()
    }

    /// What a session holds is what its journal replays to.
    fn live_states(&mut self) {
        let mut found = Vec::new();
        for life in self.sound() {
            for at in [life.started, life.ended].into_iter().flatten() {
                let (What::PolicyStarted { state, .. } | What::PolicyEnded { state, .. }) =
                    &self.w.seen[at].what
                else {
                    continue;
                };
                let shown = if Some(at) == life.ended { self.shown(life.agent, at) } else { None };
                let shown = shown.unwrap_or(at);
                let (records, latest) =
                    (self.records_at(life.agent, shown), self.records_at(life.agent, at));
                let name = self.name(life.agent);
                let excused =
                    life.failure.is_some_and(|f| f < at) || life.dropped.is_some_and(|d| d < at);
                let excused = excused || self.waited_through_cx(life, at);
                if let Some(difference) = differs(state, &records, &latest, excused) {
                    let detail = format!("{name} at #{at}: {difference}");
                    found.push(("live-state", self.write_tag(life.agent), detail));
                }
                let restored = state.restored;
                let most = if life.resumed { state.history.len() } else { 0 };
                if Some(at) == life.started && restored > most {
                    let detail = format!("{name} at #{at}: {restored} messages count as restored");
                    found.push(("restored", String::new(), detail));
                }
                let open = rules::check(&state.history).1;
                if Some(at) == life.started && life.resumed && open > 0 {
                    let detail = format!("{name} was resumed at #{at} with {open} calls open");
                    found.push(("resumed-with-open-calls", self.tag(life.agent), detail));
                }
            }
            if let Some(found_open) = self.open_at_finish(life) {
                found.push(found_open);
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// A message leaves the history only by a checkpoint made by someone who had seen it: the
    /// policy, whose session shows what was there when its last operation returned, or a context
    /// layer, which gets the history as it is.
    fn replacements(&mut self) {
        let mut found = Vec::new();
        for (&at, append) in &self.appends {
            let kept = append.kept.map_or(0, |(_, kept)| kept);
            for (n, event) in append.events[..kept].iter().enumerate() {
                let Event::ContextCheckpoint(checkpoint) = &**event else { continue };
                let agent = append.agent;
                if self.shared.contains(&agent) {
                    continue;
                }
                let Some(seen) = self.seen_for_checkpoint(agent, at) else { continue };
                let earlier = self.appends.range(seen..at).filter(|(_, a)| a.agent == agent);
                let messages = earlier.flat_map(|(_, a)| {
                    let landed = a.kept.filter(|(landed, _)| *landed > seen);
                    &a.events[..landed.map_or(0, |(_, kept)| kept)]
                });
                for lost in messages.chain(&append.events[..n]) {
                    if let Event::MessageAppended(lost) = &**lost
                        && !checkpoint.messages.iter().any(|m| Arc::ptr_eq(m, &lost.message))
                        && append.starts().is_none()
                    {
                        let detail = format!(
                            "{}: checkpoint #{at} drops {}, which its policy had not seen",
                            self.name(agent),
                            message(&lost.message)
                        );
                        found.push(("message-lost", String::new(), detail));
                    }
                }
            }
        }
        for (at, seen) in self.w.seen.iter().enumerate() {
            let What::SessionEnded { agent, error: Some(Error::StaleCheckpoint), .. } = &seen.what
            else {
                continue;
            };
            let asked = self.w.seen[..at]
                .iter()
                .rposition(|s| matches!(&s.what, What::Session { agent: a, .. } if a == agent));
            let shown = asked.and_then(|asked| self.shown(*agent, asked));
            let grew = self.appends.range(..at).any(|(_, append)| {
                let done = append.done.is_some_and(|(done, _)| Some(done) > shown && done < at);
                let changes = append.events.iter().any(|e| {
                    matches!(&**e, Event::MessageAppended(_) | Event::ContextCheckpoint(_))
                });
                append.agent == *agent && done && changes
            });
            if !grew {
                let detail = format!(
                    "{}: checkpoint refused at #{at}, though nothing had changed",
                    self.name(*agent)
                );
                found.push(("checkpoint-refused", String::new(), detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    fn policy(&self, agent: AgentId) -> Option<&PolicyPlan> {
        let name = self.w.name(agent);
        let entry = name.trim_start_matches('a').split('.').next()?.parse::<usize>().ok()?;
        Some(&self.plan.agents[entry].policy)
    }

    /// Whether the last thing that `life` journaled before `at` is an interrupt that a wait through
    /// the policy's `Cx` can have reported, which only an operation of the session then shows. A
    /// wait reports one if the inbox is closed. The moves of the simulator's own policy are seen,
    /// so it needs no such guess.
    fn waited_through_cx(&self, life: &Life, at: usize) -> bool {
        let last = self.appends.range(life.from..at).rfind(|(_, a)| a.agent == life.agent);
        let Some((&append, last)) = last else { return false };
        let interrupts =
            last.events.iter().any(|event| matches!(&**event, Event::AgentInterrupted(_)));
        let closed = self.w.seen[..append].iter().any(|seen| {
            matches!(&seen.what,
                What::Stopping { stop: Stopping::CloseInbox(a), .. } if *a == life.agent)
        });
        interrupts
            && closed
            && matches!(self.policy(life.agent), Some(PolicyPlan::Collaborative { .. }))
    }

    /// When the session of `agent` last had to show the history as it was, before `at`. `None` if
    /// its policy is not the simulator's own.
    fn shown(&self, agent: AgentId, at: usize) -> Option<usize> {
        let mut own = false;
        for (i, seen) in self.w.seen[..at].iter().enumerate().rev() {
            match &seen.what {
                What::SessionEnded { agent: a, call, .. } if *a == agent && *call != WAIT => {
                    return Some(i);
                }
                What::PolicyStarted { agent: a, .. } if *a == agent => return own.then_some(i),
                What::Session { agent: a, .. } if *a == agent => own = true,
                _ => {}
            }
        }
        None
    }

    /// When whoever made the checkpoint that `agent` journals at `at` was last shown its history.
    /// `None` if a policy that is not the simulator's own made it.
    fn seen_for_checkpoint(&self, agent: AgentId, at: usize) -> Option<usize> {
        let before = self.w.seen[..at].iter().enumerate();
        let (asked, call) = before.rev().find_map(|(i, seen)| match &seen.what {
            What::Session { agent: a, call } if *a == agent => Some((i, *call)),
            What::ContextUpdate { agent: a } if *a == agent => Some((i, "context")),
            _ => None,
        })?;
        match call {
            "checkpoint" => self.shown(agent, asked + 1),
            "context" => Some(asked),
            _ => None,
        }
    }

    /// Every started call is answered by the time its agent finishes.
    fn open_at_finish(&self, life: &Life) -> Option<(&'static str, String, String)> {
        let finish = &self.appends[&life.finish?];
        let ended = life.ended?;
        if life.failure.is_some() || !matches!(finish.done, Some((_, true))) {
            return None;
        }
        let state = replay(self.records_at(life.agent, finish.done?.0));
        let open = rules::check(&state.history).1;
        if open == 0 {
            return None;
        }
        let What::PolicyEnded { cause, panicked, result, .. } = &self.w.seen[ended].what else {
            return None;
        };
        let how = match (cause, result) {
            _ if life.dropped.is_some() => "session-call-dropped",
            _ if *panicked => "policy-panicked",
            (Some(_), _) => "stopped",
            _ => "policy-returned",
        };
        let tag = self.broken(life.agent).unwrap_or_else(|| how.into());
        let detail = format!("{} finished with {open} calls open: {how}", self.name(life.agent));
        Some(("open-calls", tag, detail))
    }

    /// A request is the journaled history, valid, and none is made after a failed write.
    fn model_calls(&mut self) {
        let mut found = Vec::new();
        for life in self.sound() {
            let end = life.ended.unwrap_or(life.to).max(life.from);
            let mut asked = None;
            let mut sent = None;
            let mut built = None;
            let mut samples = false;
            for (i, what) in self.between(life.from, end) {
                match what {
                    What::ContextUpdate { agent } if *agent == life.agent => asked = Some(i),
                    What::Session { agent, call } if *agent == life.agent => {
                        asked = Some(i);
                        samples = *call == "sample";
                    }
                    What::SessionEnded { agent, call: "build_request", error: None }
                        if *agent == life.agent =>
                    {
                        built = Some(i);
                    }
                    What::ModelCall { agent, messages } if *agent == life.agent => {
                        let name = self.name(life.agent);
                        let tag = self.tag(life.agent);
                        let (breach, open) = rules::check(messages);
                        if breach.is_some() || open > 0 {
                            let detail = format!(
                                "{name}: the request at #{i} is not a valid history: {breach:?}, \
                                 {open} calls open"
                            );
                            found.push(("request", tag.clone(), detail));
                        }
                        let failed = self.failed_before(life, asked);
                        if let (Some(failed), Some(asked)) = (failed, asked) {
                            let detail = format!(
                                "{name}: append #{failed} had failed when #{asked} led to a model \
                                 call"
                            );
                            found.push(("model-call-after-failure", String::new(), detail));
                        }
                        let at = |at| texts(&replay(self.records_at(life.agent, at)).history);
                        // An interrupt's note may have followed the request that it samples.
                        let sampled = samples.then_some(built).flatten();
                        let request = texts(messages);
                        // A policy may send a request again.
                        let again =
                            sent.replace(request.clone()).is_some_and(|sent| sent == request);
                        if life.failure.is_none_or(|f| f > i)
                            && life.dropped.is_none()
                            && !again
                            && at(i) != request
                            && sampled.is_none_or(|built| at(built) != request)
                        {
                            let detail =
                                format!("{name}: the request at #{i} is not the journaled history");
                            found.push(("request-differs", tag, detail));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// The append of `life` that its agent had been told failed before `at`, or that had failed
    /// some time before. Time passes only when nothing is left to run, so by then the agent knows.
    fn failed_before(&self, life: &Life, at: Option<usize>) -> Option<usize> {
        let at = at?;
        let failed = life.failure?;
        let (done, _) = self.appends[&failed].done?;
        if done > at {
            return None;
        }
        let told = self.between(done, at).any(
            |(_, what)| matches!(what, What::Recorded { agent, ok: false } if *agent == life.agent),
        );
        (told || self.at(done) < self.at(at)).then_some(failed)
    }

    /// Stops of the runtime `life` ran in, or cancels of it or an agent it belongs to, seen to
    /// begin before `at`: where each began and ended.
    fn stops(&self, life: &Life, at: usize) -> Vec<(usize, Option<usize>, &Stopping)> {
        let over = self.belonging_to(life);
        let phase = self.w.seen.iter().position(|s| s.phase == life.phase).unwrap_or(0);
        let mut stops = Vec::new();
        for (i, what) in self.between(phase, at.max(phase)) {
            let What::Stopping { runtime, stop } = what else { continue };
            let covers = *runtime == life.runtime
                && match stop {
                    Stopping::Cancel(agent) => over.iter().any(|life| life.agent == *agent),
                    Stopping::Shutdown | Stopping::DropHarness => true,
                    Stopping::Interrupt(..) | Stopping::CloseInbox(_) => false,
                };
            if covers {
                let ended = self.between(i, self.w.seen.len()).find_map(|(j, what)| match what {
                    What::Stopped { stop, ok: true } if *stop == i => Some(j),
                    _ => None,
                });
                stops.push((i, ended, stop));
            }
        }
        stops
    }

    /// `life` and every life it belongs to, whose end ends it.
    fn belonging_to<'b>(&'b self, life: &'b Life) -> Vec<&'b Life> {
        let mut over = vec![life];
        while let Some(child) = over.last()
            && child.lifetime != Lifetime::Detached
            && let Some(parent) = child.parent.and_then(|p| self.life_at(p, child.from))
            && parent.from < child.from
        {
            over.push(parent);
        }
        over
    }

    fn life_at(&self, agent: AgentId, at: usize) -> Option<&Life> {
        self.lives.iter().rfind(|life| life.agent == agent && life.from <= at && at <= life.to)
    }

    fn cause_of(&self, life: &Life) -> Option<(usize, Option<CancelCause>, Option<String>)> {
        let at = life.finish?;
        self.appends[&at].events.iter().find_map(|e| match &**e {
            Event::AgentFinished(finished) => {
                Some((at, finished.cancel_cause, finished.error.clone()))
            }
            _ => None,
        })
    }

    /// The cause an agent reports is the one that came first.
    fn causes(&mut self) {
        let mut found = Vec::new();
        for life in self.sound() {
            let (Some((at, cause, error)), Some(ended)) = (self.cause_of(life), life.ended) else {
                continue;
            };
            let name = self.name(life.agent);
            let stops = self.stops(life, at);
            let is_cancel = |s: &Stopping| matches!(s, Stopping::Cancel(_));
            let shutdown = stops.iter().find(|(_, _, s)| !is_cancel(s));
            let cancel = stops.iter().find(|(_, _, s)| is_cancel(s));
            let mut wrong = |tag: &str, detail: String| {
                found.push(("cause", tag.to_string(), format!("{name}: {detail}")));
            };
            match cause {
                Some(CancelCause::Cancelled) if cancel.is_none() => {
                    let ended = |life: &Life| self.call_ended(life, at);
                    let over = self.belonging_to(life);
                    let finished = |l: &&Life| l.ended.is_some_and(|ended| ended < at);
                    let parent_finished = over[1..].iter().any(finished);
                    if !over.into_iter().any(ended) {
                        wrong(
                            match shutdown {
                                Some(_) => "cancelled-by-shutdown",
                                None if parent_finished => "cancelled-by-parent-finished",
                                None => "cancelled",
                            },
                            "it reports it was cancelled, but nobody cancelled it".into(),
                        );
                    }
                }
                Some(CancelCause::ParentFinished) => {
                    // An ancestor that finishes stops all that belong to it.
                    let over = self.belonging_to(life);
                    let mut over = over[1..].iter();
                    match over.find(|l| l.ended.is_some_and(|ended| ended < at)) {
                        None => wrong("parent-finished", "its parent had not finished".into()),
                        Some(parent) => {
                            if let Some(by) = self.stopped_by(parent) {
                                let tag = match by {
                                    CancelCause::ShutDown => "parent-finished-for-shutdown",
                                    _ => "parent-finished-for-cancel",
                                };
                                let detail = format!(
                                    "it reports that its parent finished, but {by:?} stopped both"
                                );
                                wrong(tag, detail);
                            }
                        }
                    }
                }
                Some(CancelCause::ShutDown) => match shutdown {
                    None => wrong("shutdown", "it reports a shutdown there was not".into()),
                    Some((begun, _, _)) => {
                        let first = stops.iter().any(|(cancel, ended, stop)| {
                            matches!(stop, Stopping::Cancel(a) if *a == life.agent)
                                && ended.is_some_and(|ended| ended < *begun)
                                && life.started.is_some_and(|started| *cancel > started)
                        });
                        if first {
                            let detail = "it reports a shutdown, but was cancelled before it";
                            wrong("shutdown-after-cancel", detail.into());
                        }
                    }
                },
                None => {
                    let missed = stops.iter().any(|(begun, done, stop)| {
                        matches!(stop, Stopping::Cancel(a) if *a == life.agent)
                            && *begun > life.from
                            && done.is_some_and(|done| done < ended)
                    });
                    if missed {
                        wrong("none", "it was cancelled before its policy returned".into());
                    }
                }
                _ => {}
            }
            let What::PolicyEnded { result: Err(Error::Cancelled), .. } = &self.w.seen[ended].what
            else {
                continue;
            };
            if cause == Some(CancelCause::ShutDown)
                && life.failure.is_none()
                && error != Some(Error::ShutDown.to_string())
            {
                wrong("error", format!("a shutdown stopped it, but it reports {error:?}"));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// What had certainly stopped `life` by the time its policy ended: the cause its policy could
    /// read then, or else what its finish reports, if a call to stop it for that had returned. A
    /// stop that comes later finds its sub-agents told that it finished.
    fn stopped_by(&self, life: &Life) -> Option<CancelCause> {
        let ended = life.ended?;
        let What::PolicyEnded { cause: read, .. } = &self.w.seen[ended].what else { return None };
        let (_, reported, _) = self.cause_of(life)?;
        let returned = |by: &CancelCause| {
            self.stops(life, ended).iter().any(|(begun, done, stop)| {
                matches!(stop, Stopping::Cancel(_)) == (*by == CancelCause::Cancelled)
                    && *begun > life.from
                    && done.is_some_and(|done| done < ended)
            })
        };
        let stop = |by: &CancelCause| *by != CancelCause::ParentFinished;
        read.filter(stop).or_else(|| reported.filter(stop).filter(returned))
    }

    /// Whether the call `life` was spawned under may have ended before `at` for a reason other
    /// than a shutdown.
    fn call_ended(&self, life: &Life, at: usize) -> bool {
        let (Lifetime::Call, Some(parent)) = (life.lifetime, life.parent) else { return false };
        let name = self.w.name(life.agent);
        let call = self.between(0, life.from).find_map(|(_, what)| match what {
            What::Spawning { label, call, .. } if *label == name => Some(*call),
            _ => None,
        });
        // A sub-agent of the policy itself belongs to no call.
        let Some(Some(call)) = call else { return true };
        self.between(0, at).any(|(_, what)| match what {
            What::ToolStarted { call: c, invoked: true, .. } => *c == call,
            What::ToolEnded { call: c, stopped: false, .. } => *c == call,
            What::LayerEnded { call: c, returned: true } => *c == call,
            What::SessionDropped { agent, .. } => *agent == parent,
            What::Stopping { stop: Stopping::Interrupt(agent, _), .. } => *agent == parent,
            // Its result could not be journaled, or another call's could not.
            What::Appended { append, ok: false } => self.appends[append].agent == parent,
            _ => false,
        })
    }

    /// An error is one the program caused. An operation that a stop ended reports the stop.
    fn errors(&mut self) {
        let mut found = Vec::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let mut waits = false;
            let (agent, error) = match &seen.what {
                What::PolicyEnded { agent, result: Err(error), panicked: false, .. } => {
                    // Its last session call failed with the error, if it is known.
                    waits = self.w.seen[..i].iter().rev().find_map(|s| match &s.what {
                        What::SessionEnded { agent: a, call, .. } if a == agent => Some(*call),
                        _ => None,
                    }) == Some("recv");
                    (*agent, error.clone())
                }
                // The checks of the journal and of the live history see that it changed neither.
                What::SessionEnded {
                    call: REFUSED_PUSH, error: Some(Error::Failed(why)), ..
                } if why.starts_with("the message cannot be appended: ") => {
                    continue;
                }
                What::SessionEnded { agent, call, error: Some(error) } => {
                    waits = *call == "recv";
                    (*agent, error.clone())
                }
                What::Answered { token, result: Outcome::Err(Error::ErrorReply(error)) } => {
                    let to = self.between(0, i).find_map(|(_, what)| match what {
                        What::Requesting { token: t, to } if t == token => Some(*to),
                        _ => None,
                    });
                    let Some(to) = to else { continue };
                    (to, Error::clone(error))
                }
                _ => continue,
            };
            let Some(life) = self
                .lives
                .iter()
                .rfind(|life| life.agent == agent && life.phase == seen.phase && life.from < i)
            else {
                continue;
            };
            if !self.is_sound(life) {
                continue;
            }
            if let Some(tag) = self.unexplained(life, i, &error) {
                let tag = match tag.as_str() {
                    "interrupted-by-nobody" if waits => "recv-interrupted-by-nobody".into(),
                    _ => tag,
                };
                let detail = format!("{} at #{i}: nothing explains `{error}`", self.name(agent));
                found.push(("error", tag, detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// `None` when something that happened before `at` explains `error` in `life`, and otherwise
    /// what is wrong with it.
    fn unexplained(&self, life: &Life, at: usize, error: &Error) -> Option<String> {
        let agent = life.agent;
        let stopped = !self.stops(life, at).is_empty()
            || self.belonging_to(life).into_iter().any(|over| {
                self.call_ended(over, at)
                    || over.agent != agent && over.ended.is_some_and(|ended| ended < at)
            });
        let fired = |io: Io, faults: &[Fault]| {
            self.w.fired.iter().any(|(key, fault)| {
                key.split(' ').nth(1) == Some(&self.w.name(agent))
                    && Io::of(key) == io
                    && (faults.is_empty() || faults.contains(fault))
            })
        };
        let is_moves = |checker: &Self| matches!(checker.policy(agent), Some(PolicyPlan::Moves(_)));
        let refused_reply =
            fired(Io::Reply, &[Fault::SameIds]) || fired(Io::Model, &[Fault::OtherRole]);
        let unexplained = || Some(self.broken(agent).unwrap_or_else(|| "unexplained".into()));
        match error {
            Error::Cancelled | Error::ShutDown if stopped => None,
            Error::Interrupted => {
                let interrupted = self.between(0, at).any(|(_, what)| {
                    matches!(what, What::Stopping { stop: Stopping::Interrupt(a, _), .. } if *a == agent)
                });
                (!interrupted).then(|| "interrupted-by-nobody".into())
            }
            Error::Provider(_) | Error::UnexpectedStop(_) | Error::BudgetExceeded { .. } => None,
            Error::Closed => None,
            Error::Journal(_)
                if life.failure.is_some() || life.dropped.is_some() || fired(Io::Load, &[]) =>
            {
                None
            }
            Error::Failed(why)
                if why.contains("sim:")
                    || why.contains("no acceptable reply")
                    || why.contains("needs a prompt") =>
            {
                None
            }
            _ if refused_reply && self.broken(agent).is_none() => None,
            // `replacements` checks each refusal.
            Error::StaleCheckpoint if is_moves(self) => None,
            Error::UnansweredToolUses(_) if is_moves(self) && life.dropped.is_some() => None,
            Error::Failed(_) | Error::AgentTaskFailed(_)
                if self.broken(agent).is_none() && stopped =>
            {
                Some("stop-reported-as-failure".into())
            }
            _ => unexplained(),
        }
    }

    /// An interrupt is reported exactly once.
    fn interrupts(&mut self) {
        let mut found = Vec::new();
        for agent in self.w.agents() {
            if self.shared.contains(&agent) {
                continue;
            }
            let journaled = of(&self.w.records, agent)
                .filter(|r| matches!(&*r.event, Event::AgentInterrupted(_)))
                .count();
            let asked = self.w.seen.iter().filter(|s| {
                matches!(&s.what, What::Stopping { stop: Stopping::Interrupt(a, _), .. } if *a == agent)
            });
            if journaled > asked.count() {
                let detail = format!("{}: more interrupts journaled than made", self.name(agent));
                found.push(("interrupt", "twice".to_string(), detail));
            }
        }
        for life in self.sound() {
            let (Some(started), Some(ended), Some(finish)) =
                (life.started, life.ended, life.finish)
            else {
                continue;
            };
            let state = replay(self.records_at(life.agent, finish));
            if life.failure.is_some()
                || life.dropped.is_some()
                || rules::check(&state.history).1 > 0
            {
                continue;
            }
            let reported = self
                .between(started, ended)
                .filter(|(_, what)| {
                    matches!(what, What::SessionEnded { agent, call, error: Some(Error::Interrupted) }
                        if *agent == life.agent && *call != "sample")
                })
                .count();
            let journaled = self
                .appends
                .range(started..=finish)
                .filter(|(_, a)| a.agent == life.agent)
                .flat_map(|(_, a)| &a.events)
                .filter(|e| matches!(&***e, Event::AgentInterrupted(_)))
                .count();
            if journaled < reported {
                let detail = format!(
                    "{}: session calls reported {reported} interrupts, and {journaled} were \
                     journaled",
                    self.name(life.agent)
                );
                found.push(("interrupt", "lost".into(), detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// A reply its sender was told arrived did arrive, and a request gets the reply made to it.
    fn requests(&mut self) {
        let mut answers: BTreeMap<&String, &Outcome<String>> = BTreeMap::new();
        for seen in &self.w.seen {
            if let What::Answered { token, result } = &seen.what {
                answers.insert(token, result);
            }
        }
        let mut found = Vec::new();
        for seen in &self.w.seen {
            let What::Replied { token, ok: true } = &seen.what else { continue };
            match answers.get(token) {
                Some(Outcome::Err(error)) => found.push((
                    "reply-lost",
                    format!("the reply to {token} was accepted, but the request failed: {error}"),
                )),
                Some(Outcome::Ok(reply)) if *reply != format!("re {token}") => {
                    found.push(("reply-mixed-up", format!("{token} was answered {reply}")));
                }
                _ => {}
            }
        }
        for (check, detail) in found {
            self.broke(check, "", detail);
        }
    }

    /// A tool's token stops with its call, and its result is the one journaled, whatever stops the
    /// agent once the tool has returned.
    fn tools(&mut self) {
        let mut found = Vec::new();
        let mut calls: BTreeMap<u64, (AgentId, Option<&String>)> = BTreeMap::new();
        // Calls another tool made, which answer nothing themselves.
        let mut nested = BTreeSet::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            match &seen.what {
                What::ToolStarted { agent, call, tool_use, invoked } => {
                    calls.insert(*call, (*agent, tool_use.as_ref()));
                    if *invoked {
                        nested.insert(*call);
                    }
                }
                What::ToolEnded { agent, call, result: Some(Ok(text) | Err(text)), .. } => {
                    let id = calls.get(call).and_then(|(_, id)| *id);
                    if let Some(answer) = id.and_then(|id| self.answer(*agent, id, i))
                        && !nested.contains(call)
                        && !answer.starts_with("result ")
                        && text != "panicked"
                    {
                        let name = self.name(*agent);
                        let detail =
                            format!("{name}: call {call} returned `{text}`, answered `{answer}`");
                        found.push(("result-lost", detail));
                    }
                }
                What::Token { agent, call, cancelled: false } => {
                    let detail = format!(
                        "{}: call {call} ended, and the token it gave out is not cancelled",
                        self.name(*agent)
                    );
                    found.push(("token", detail));
                }
                _ => {}
            }
        }
        for record in &self.w.records {
            let Event::MessageAppended(appended) = &*record.event else { continue };
            for result in appended.message.content.iter().filter_map(|b| b.as_tool_result()) {
                let text = harness_core::render_text(&result.content);
                let Some(call) = text.strip_prefix("result ").and_then(|n| n.parse().ok()) else {
                    continue;
                };
                let of = calls.get(&call);
                if of.is_some_and(|(agent, id)| {
                    *agent != appended.agent || id.is_some_and(|id| *id != result.id)
                }) {
                    let detail = format!("the result of call {call} answers {}", result.id);
                    found.push(("result-mixed-up", detail));
                }
            }
        }
        for (check, detail) in found {
            self.broke(check, "", detail);
        }
    }

    /// The text of the first answer to the call `id` of `agent` journaled after `at`, in the life
    /// it has then.
    fn answer(&self, agent: AgentId, id: &str, at: usize) -> Option<String> {
        let life = self.lives.iter().rfind(|l| l.agent == agent && l.from < at)?;
        if !self.is_sound(life) {
            return None;
        }
        if life.failure.is_some() || life.dropped.is_some() || self.broken(agent).is_some() {
            return None;
        }
        let appends = self.appends.range(at..life.to).filter(|(_, a)| a.agent == agent);
        appends.flat_map(|(_, append)| &append.events).find_map(|event| match &**event {
            Event::MessageAppended(appended) => {
                let mut results =
                    appended.message.content.iter().filter_map(|b| b.as_tool_result());
                results.find(|r| r.id == id).map(|r| harness_core::render_text(&r.content))
            }
            _ => None,
        })
    }

    /// A sub-agent finishes before the agent or the call it belongs to does.
    fn sub_agents(&mut self) {
        let mut found = Vec::new();
        for life in self.sound() {
            let (Some(parent), Some(finish), true) = (life.parent, life.finish, life.kept) else {
                continue;
            };
            if life.lifetime == Lifetime::Detached || self.shared.contains(&parent) {
                continue;
            }
            let Some(over) = self.life_at(parent, life.from) else { continue };
            let done = self.appends[&finish].done.map_or(usize::MAX, |(done, _)| done);
            let name = self.name(life.agent);
            if over.finish.is_some_and(|over| over < done) {
                let detail = format!("{name} finished after the agent it belongs to");
                found.push(("sub-agent-outlives-agent", String::new(), detail));
            }
            if life.lifetime != Lifetime::Call || over.dropped.is_some() {
                continue;
            }
            let tool_use = self.appends[&life.from].starts().and_then(|s| s.tool_use.clone());
            let Some(tool_use) = tool_use else { continue };
            let answered = self.appends.range(life.from..).find(|(_, append)| {
                append.agent == parent
                    && append.phase == life.phase
                    && append.events.iter().any(|e| match &**e {
                        Event::MessageAppended(m) => m
                            .message
                            .content
                            .iter()
                            .filter_map(|b| b.as_tool_result())
                            .any(|r| r.id == tool_use),
                        _ => false,
                    })
            });
            if answered.is_some_and(|(at, _)| *at < done) {
                let detail = format!("{name} finished after the result of the call it belongs to");
                let tag = self.broken(parent).unwrap_or_default();
                found.push(("sub-agent-outlives-call", tag, detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// Each subscription saw what its runtime journaled, in order.
    fn subscriptions(&mut self) {
        let mut found = Vec::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::SubscriptionEnded { runtime } = seen.what else { continue };
            let mut received: BTreeMap<AgentId, Vec<&Arc<Event>>> = BTreeMap::new();
            for before in self.w.seen[..i].iter().filter(|s| s.phase == seen.phase) {
                if let What::Received { runtime: r, event } = &before.what
                    && *r == runtime
                    && let Some(agent) = event.agent()
                {
                    received.entry(agent).or_default().push(event);
                }
            }
            for agent in self.w.agents() {
                let mut received =
                    received.remove(&agent).unwrap_or_default().into_iter().peekable();
                let of =
                    |a: &&Append| a.agent == agent && a.phase == seen.phase && a.runtime == runtime;
                let mut kept: Vec<&Append> = self.appends.values().filter(of).collect();
                kept.sort_by_key(|a| a.kept.map_or(usize::MAX, |(at, _)| at));
                let same = |a: &Arc<Event>, b: &Arc<Event>| {
                    Arc::ptr_eq(a, b)
                        || serde_json::to_value(&**a).ok() == serde_json::to_value(&**b).ok()
                };
                let mut wrong = None;
                for append in kept {
                    for written in &append.events {
                        let failed = append.failed();
                        if received.peek().is_some_and(|next| {
                            if failed { Arc::ptr_eq(next, written) } else { same(next, written) }
                        }) {
                            received.next();
                        } else if matches!(append.done, Some((done, true)) if done < i) {
                            wrong.get_or_insert(format!("missed {}", event(written)));
                        }
                    }
                }
                if let Some(extra) = received.next() {
                    wrong.get_or_insert(format!("saw {} out of place", event(extra)));
                }
                if let Some(wrong) = wrong {
                    let detail = format!("the subscription {wrong}, of {}", self.name(agent));
                    found.push((self.write_tag(agent), detail));
                }
            }
        }
        for (tag, detail) in found {
            self.broke("subscription", tag, detail);
        }
    }

    /// The usage a handle reports is that of the model calls its agent journaled.
    fn usage(&mut self) {
        let mut found = Vec::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Used { agent, model_calls, input_tokens } = seen.what else { continue };
            let mut lives = self.lives.iter().filter(|l| l.agent == agent && l.phase == seen.phase);
            let (Some(life), None) = (lives.next(), lives.next()) else { continue };
            if !self.is_sound(life) || life.failure.is_some() || life.dropped.is_some() {
                continue;
            }
            let mut journaled = (0, 0);
            for (_, append) in self.appends.range(life.from..i) {
                for event in append.events.iter().filter(|_| append.agent == agent) {
                    if let Event::ModelCallCompleted(completed) = &**event {
                        journaled.0 += 1;
                        journaled.1 += completed.usage.input_tokens;
                    }
                }
            }
            if journaled != (model_calls, input_tokens) {
                let detail = format!(
                    "{} reports {model_calls} model calls and {input_tokens} tokens, and \
                     journaled {journaled:?}",
                    self.name(agent)
                );
                found.push(detail);
            }
        }
        for detail in found {
            self.broke("usage", "", detail);
        }
    }

    /// Nothing is left running, everything asked for ended, and a started agent can be reached.
    fn endings(&mut self, panics: &[String]) {
        for end in self.ends {
            match end {
                End::Done | End::Crashed => {}
                End::Stuck => {
                    let open: i32 = self.w.seen.iter().map(|s| s.what.recovering()).sum();
                    let tag = if open > 0 { "recovering" } else { "" };
                    self.broke(
                        "stuck",
                        tag,
                        "nothing can run, and the runtime has not shut down".into(),
                    );
                }
                End::Livelock => {
                    self.broke("livelock", "", "it runs on without end".into());
                }
            }
        }
        for panic in panics.iter().filter(|panic| !panic.contains("sim:")) {
            self.broke("panic", "", format!("a task panicked: {panic}"));
        }
        let mut found = Vec::new();
        let mut recovering = 0;
        for (i, seen) in self.w.seen.iter().enumerate() {
            recovering += seen.what.recovering();
            match &seen.what {
                What::Quiet { unfinished, live, .. } if *unfinished + *live > 0 => {
                    let detail =
                        format!("{unfinished} tasks and {live} agents are left after the shutdown");
                    let tag = if recovering > 0 { "recovering" } else { "" };
                    found.push(("left-running", tag.into(), detail));
                }
                What::Listed { agent, listed: false }
                    if !self.shared.contains(agent)
                        && self.life_at(*agent, i).is_some_and(|life| life.started.is_some()) =>
                {
                    let detail = format!(
                        "{} is not listed some time after its AgentSpawned was seen",
                        self.name(*agent)
                    );
                    found.push(("unlisted", String::new(), detail));
                }
                What::Reachable { agent, reached: false } if !self.shared.contains(agent) => {
                    let returned = |life: &&Life| {
                        life.agent == *agent && life.started_by.is_some_and(|(at, _)| at < i)
                    };
                    let life = self.lives.iter().filter(returned).max_by_key(|l| l.started_by);
                    if life.is_some_and(|life| {
                        life.ended.is_none_or(|ended| ended > i)
                            && life.finish.is_none_or(|finish| finish > i)
                    }) {
                        let detail = format!(
                            "{} was started, and cannot be reached at #{i}",
                            self.name(*agent)
                        );
                        found.push(("unreachable", String::new(), detail));
                    }
                }
                _ => {}
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// Every agent in the journal can be resumed, with its history as journaled, and again.
    fn probes(&mut self, probes: &[Probe]) {
        let mut found = Vec::new();
        for probe in probes.iter().filter(|probe| !self.shared.contains(&probe.agent)) {
            let name = self.name(probe.agent);
            let expected = &self.replayed[&probe.agent];
            let tag = self.tag(probe.agent);
            let how = match probe.instructions {
                None => "as it was".into(),
                Some(new) => format!("with instructions `{new}`"),
            };
            let live = match &probe.result {
                Ok(live) => live,
                Err(error) => {
                    let detail = format!("{name} cannot be resumed {how}: {error}");
                    found.push(("unresumable", tag, detail));
                    continue;
                }
            };
            let (mut was, mut is) = (texts(&expected.history), texts(&live.history));
            if probe.instructions.is_some() {
                for (history, texts) in [(&expected.history, &mut was), (&live.history, &mut is)] {
                    if history.first().is_some_and(|m| m.role == Role::System) {
                        texts.remove(0);
                    }
                }
            }
            let open = rules::check(&live.history).1;
            if open > 0 {
                let detail = format!("{name}, resumed {how}, has {open} calls open");
                found.push(("resumed-with-open-calls", tag.clone(), detail));
            }
            let repaired = is.len() == was.len() + 1
                && live.history.last().is_some_and(|m| m.role == Role::Tool);
            let same = is.starts_with(&was) && (is.len() == was.len() || repaired);
            if !same || live.turn != expected.turn {
                let detail = format!("{name}, resumed {how}, holds {is:?}, journaled {was:?}");
                found.push(("resumed-differs", tag, detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }
}

fn how<T>(outcome: &Outcome<T>) -> &'static str {
    match outcome {
        Outcome::Ok(_) => "returned",
        Outcome::Err(_) => "failed",
        Outcome::Dropped => "dropped",
    }
}

/// How `live` differs from what `records` replay to, and its turn, which is of the moment, from
/// `latest`. If `excused`, the records of the last append may be missing from it.
fn differs(live: &Live, records: &[&Stored], latest: &[&Stored], excused: bool) -> Option<String> {
    let whole = replay(records.iter().copied());
    let turn = replay(latest.iter().copied()).turn;
    let turns = turn == live.turn || excused && live.turn.checked_add(1) == Some(turn);
    let same = |state: &Replayed| {
        texts(&state.history) == texts(&live.history)
            && turns
            && state.last == live.last
            && state.interrupted == live.interrupted
    };
    if same(&whole) {
        return None;
    }
    if excused {
        let changes = |r: &&&Stored| {
            matches!(
                &*r.event,
                Event::MessageAppended(_)
                    | Event::ContextCheckpoint(_)
                    | Event::AgentInterrupted(_)
            )
        };
        if let Some(last) = records.iter().rfind(changes) {
            let without = records.iter().copied().filter(|r| r.append != last.append);
            if same(&replay(without)) {
                return None;
            }
        }
    }
    Some(format!(
        "its session holds {:?}, turn {}, last reply {:?}, interrupted {}; its journal replays to \
         {:?}, turn {}, last reply {:?}, interrupted {}",
        texts(&live.history),
        live.turn,
        live.last,
        live.interrupted,
        texts(&whole.history),
        turn,
        whole.last,
        whole.interrupted
    ))
}
