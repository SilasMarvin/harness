//! What the journal, a subscription and a handle say of a run.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::Arc;

use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::event::DropReason;
use harness_core::event::ToolCallOrigin;
use serde_json::Value;

use super::Append;
use super::Checker;
use super::Life;
use super::is_drawn;
use super::is_elsewhere;
use super::replay;
use super::texts;
use crate::plan::Fault;
use crate::plan::Io;
use crate::policy::TRY;
use crate::sched::End;
use crate::world::SMALL;
use crate::world::Stopping;
use crate::world::What;

type Found = Vec<(&'static str, String, String)>;

impl Checker<'_> {
    pub(super) fn reports(&mut self) {
        let mut found = Found::new();
        self.emissions(&mut found);
        self.after_finish(&mut found);
        self.marks(&mut found);
        self.lags(&mut found);
        for life in self.sound() {
            self.waits_for_writes(life, &mut found);
            self.call_ends(life, &mut found);
            self.failed_streams(life, &mut found);
            self.deltas(life, &mut found);
            self.attempts(life, &mut found);
            self.attempts_accounted(life, &mut found);
            self.drop_reasons(life, &mut found);
        }
        self.handles(&mut found);
        self.running_snapshots(&mut found);
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    fn done(&self, phase: usize) -> bool {
        self.ends.get(phase) == Some(&End::Done)
    }

    /// An event is sent to subscribers once its append has returned, and not if it failed.
    fn emissions(&self, found: &mut Found) {
        let mut appends: BTreeMap<*const Event, &Append> = BTreeMap::new();
        for append in self.appends.values() {
            for event in &append.events {
                appends.insert(Arc::as_ptr(event), append);
            }
        }
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Received { event, .. } = &seen.what else { continue };
            let Some(append) = appends.get(&Arc::as_ptr(event)) else {
                let detail = format!("the subscription yielded {event:?}, which nothing appended");
                found.push(("emitted", "unknown".into(), detail));
                continue;
            };
            if !matches!(append.done, Some((done, true)) if done < i) {
                let name = self.name(append.agent);
                let detail = format!(
                    "{name}: the subscription yielded an event of append #{} at #{i}, and the \
                     append returned {:?}",
                    append.seen, append.done
                );
                found.push(("emitted", "early".into(), detail));
            }
        }
    }

    /// Nothing of an agent is published after its finish, until it is resumed.
    fn after_finish(&self, found: &mut Found) {
        let mut finishes: BTreeMap<*const Event, &Append> = BTreeMap::new();
        for append in self.appends.values().filter(|append| append.finishes()) {
            finishes.extend(append.events.iter().map(|event| (Arc::as_ptr(event), append)));
        }
        let mut finished: BTreeMap<_, (usize, usize)> = BTreeMap::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let (What::Received { runtime, event } | What::Telemetry { runtime, event }) =
                &seen.what
            else {
                continue;
            };
            let Some(agent) = event.agent() else { continue };
            let of = (seen.phase, *runtime, agent);
            match &**event {
                Event::AgentFinished(_) => {
                    let asked = finishes.get(&Arc::as_ptr(event)).map_or(i, |append| append.seen);
                    finished.insert(of, (asked, i));
                }
                Event::AgentSpawned(_) => _ = finished.remove(&of),
                event => {
                    if let Some((asked, finish)) = finished.get(&of) {
                        let dropped = matches!(event, Event::DeliveryDropped(_));
                        if dropped && self.drops_for_a_start(of, *asked, i) {
                            continue;
                        }
                        let detail = format!(
                            "{}: `{}` was yielded at #{i}, and its finish at #{finish}",
                            self.name(agent),
                            event.tag()
                        );
                        found.push(("emitted", "after-finish".into(), detail));
                    }
                }
            }
        }
    }

    /// Whether a delivery dropped at `at`, after the finish whose append was seen at `finish`, may
    /// have been sent to a start of the agent that failed, which is no run of it, or to an abandon
    /// whose own finish was still to come.
    fn drops_for_a_start(
        &self,
        (phase, runtime, agent): (usize, usize, AgentId),
        finish: usize,
        at: usize,
    ) -> bool {
        let abandoned = self.appends.range(finish + 1..).any(|(_, append)| {
            append.abandons()
                && (append.phase, append.runtime, append.agent) == (phase, runtime, agent)
        });
        self.between(0, at).any(|(asked, what)| {
            let abandons = match what {
                What::Resuming { runtime: r, agent: a, .. } if (*r, *a) == (runtime, agent) => {
                    false
                }
                What::Abandoning { runtime: r, agent: a, .. } if (*r, *a) == (runtime, agent) => {
                    true
                }
                _ => return false,
            };
            let returned = self.returned(asked);
            let over_before = returned.is_some_and(|(r, _)| self.at(r) < self.at(finish));
            let failed = !matches!(returned, Some((_, "returned")));
            self.w.seen[asked].phase == phase && !over_before && (failed || abandons && abandoned)
        })
    }

    /// A write that was asked for is made, whoever dropped the `Cx::record` that asked for it.
    fn asked_records(
        &self,
        agent: AgentId,
        number: u64,
        i: usize,
        written: bool,
        found: &mut Found,
    ) {
        let phase = self.w.seen[i].phase;
        let returned = || {
            self.w.seen[i..]
                .iter()
                .any(|seen| matches!(seen.what, What::Recorded { number: n, .. } if n == number))
        };
        let failed = || {
            let fails = |life: &Life| life.agent == agent && life.failure.is_some();
            self.lives.iter().any(fails)
                || self.appends.values().any(|a| a.agent == agent && a.failed())
        };
        let sound = |life: &Life| {
            life.agent != agent
                || life.phase != phase
                || self.is_sound(life) && life.finish.is_some()
        };
        if !written && self.done(phase) && !returned() && !failed() && self.lives.iter().all(sound)
        {
            let detail = format!(
                "{}: mark {number}, asked to be recorded at #{i}, is not in the journal",
                self.name(agent)
            );
            found.push(("record", "lost".into(), detail));
        }
    }

    /// An event `Cx::record` recorded is in the journal when it returns, and one `Cx::emit` sent
    /// reaches the subscription and no journal.
    fn marks(&self, found: &mut Found) {
        let number = |event: &Event| match event {
            Event::Custom(custom) => custom.data.get("number").and_then(Value::as_u64),
            _ => None,
        };
        let mut journaled = BTreeMap::new();
        for append in self.appends.values() {
            for number in append.events.iter().filter_map(|event| number(event)) {
                journaled.insert(number, append.done);
            }
        }
        let telemetry = self.w.seen.iter().filter_map(|seen| match &seen.what {
            What::Telemetry { event, .. } => number(event),
            _ => None,
        });
        let telemetry: BTreeSet<u64> = telemetry.collect();
        for (i, seen) in self.w.seen.iter().enumerate() {
            match &seen.what {
                What::Recording { agent, number } => {
                    self.asked_records(*agent, *number, i, journaled.contains_key(number), found);
                }
                What::Recorded { runtime, agent, number, ok } => {
                    let written = journaled.get(number).copied().flatten();
                    let failed = || {
                        self.appends.range(..i).any(|(_, append)| {
                            append.agent == *agent
                                && matches!(append.done, Some((done, false)) if done < i)
                        })
                    };
                    let good = match ok {
                        true => matches!(written, Some((done, true)) if done < i),
                        // Maybe one that an earlier life of the agent left in the background.
                        false if self.is_test_agent(*agent) => {
                            failed() || self.is_going_down(*runtime, seen.phase, i)
                        }
                        false => {
                            self.lives.iter().filter(|life| life.agent == *agent).any(|life| {
                                life.failure.is_some_and(|failure| failure < i)
                                    || life.ended.is_some_and(|ended| ended < i)
                                    || !self.is_sound(life)
                            })
                        }
                    };
                    if !good {
                        let detail = format!(
                            "{}: recording mark {number} returned {ok} at #{i}, and its append \
                             {written:?}",
                            self.name(*agent)
                        );
                        found.push(("record", String::new(), detail));
                    }
                }
                What::Emitted { runtime, agent, number, error: Some(error) } => {
                    // One whose journal failed may have ended with no finish.
                    let over = |life: &Life| {
                        (life.agent, life.phase) == (*agent, seen.phase)
                            && life.finish.or(life.failure).is_some_and(|over| over < i)
                    };
                    // A shutdown ends a test agent.
                    let test = || {
                        self.is_test_agent(*agent) && self.is_going_down(*runtime, seen.phase, i)
                    };
                    let over = matches!(error, Error::Closed)
                        && (self.lives.iter().any(over) || test() || self.shared.contains(agent));
                    if !over || telemetry.contains(number) || journaled.contains_key(number) {
                        let detail = format!(
                            "{}: emitting mark {number} at #{i} failed with `{error}`; it was \
                             received: {}, journaled: {}",
                            self.name(*agent),
                            telemetry.contains(number),
                            journaled.contains_key(number)
                        );
                        found.push(("emit", "refused".into(), detail));
                    }
                }
                What::Emitted { runtime, agent, number, error: None } => {
                    // A subscription ends with its runtime.
                    let subscribed =
                        !self.is_going_down(*runtime, seen.phase, i) && self.done(seen.phase);
                    if subscribed && !telemetry.contains(number) || journaled.contains_key(number) {
                        let detail = format!(
                            "{}: mark {number}, emitted at #{i}, was received: {}, journaled: {}",
                            self.name(*agent),
                            telemetry.contains(number),
                            journaled.contains_key(number)
                        );
                        found.push(("emit", String::new(), detail));
                    }
                }
                _ => {}
            }
        }
    }

    /// A subscription that nothing reads holds the latest events it has room for, durable ones
    /// rather than telemetry, and says how many it dropped.
    fn lags(&self, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Lagging { runtime, events } = &seen.what else { continue };
            let emitted = self.w.seen[..i].iter().filter(|s| s.phase == seen.phase);
            let emitted = emitted.filter_map(|s| match &s.what {
                What::Received { runtime: r, event } | What::Telemetry { runtime: r, event }
                    if r == runtime =>
                {
                    Some(event)
                }
                _ => None,
            });
            let mut held: VecDeque<&Arc<Event>> = VecDeque::new();
            let mut dropped = 0;
            for event in emitted {
                held.push_back(event);
                if held.len() > SMALL {
                    let oldest = held.iter().position(|event| !event.is_durable());
                    held.remove(oldest.unwrap_or(0));
                    dropped += 1;
                }
            }
            let mut events = &events[..];
            let mut told = 0;
            if let Some(Event::Lagged(lagged)) = events.first().map(|event| &**event) {
                told = lagged.dropped;
                events = &events[1..];
            }
            let same = events.len() == held.len()
                && events.iter().zip(held).all(|(yielded, held)| Arc::ptr_eq(yielded, held));
            if told != dropped || !same {
                let detail = format!(
                    "a subscription with room for {SMALL} was told it missed {told} of the \
                     {dropped} events it did, and the rest are the right ones: {same}"
                );
                found.push(("lag", String::new(), detail));
            }
        }
    }

    /// An agent goes on only once the message it appended is journaled.
    fn waits_for_writes(&self, life: &Life, found: &mut Found) {
        let messages = |append: &Append| {
            append.events.iter().any(|event| matches!(&**event, Event::MessageAppended(_)))
        };
        // What something else was told of an interrupt may be written between the end of a call
        // and its return.
        let beside = |at: usize, begun: usize, append: &Append| {
            let is_it = |e: &Arc<Event>| matches!(&**e, Event::AgentInterrupted(_));
            matches!(self.w.seen[at].what, What::SessionEnded { .. })
                && self.at(begun) == self.at(at)
                && append.events.iter().any(is_it)
        };
        let open = |at: usize| {
            self.appends_of(life).find(|(begun, append)| {
                *begun < at
                    && messages(append)
                    && append.done.is_none_or(|(done, _)| done > at)
                    && !beside(at, *begun, append)
            })
        };
        let end = life.ended.unwrap_or(life.to).min(life.failure.unwrap_or(usize::MAX));
        for (i, what) in self.between(life.from, end) {
            let goes_on = match what {
                // None of these waits for what else the session writes.
                What::SessionEnded { call: "recv" | "sample" | TRY, .. } => false,
                What::ContextUpdate { agent }
                | What::ModelCall { agent, .. }
                | What::SessionEnded { agent, error: None, .. } => *agent == life.agent,
                _ => false,
            };
            if goes_on && let Some((at, _)) = open(i) {
                let detail = format!(
                    "{} went on at #{i}, and append #{at} had not returned",
                    self.name(life.agent)
                );
                found.push(("unjournaled", String::new(), detail));
                return;
            }
        }
    }

    /// Everything of `life` the subscription yielded, and where.
    fn yielded(&self, life: &Life) -> impl Iterator<Item = (usize, &Event)> {
        let (agent, runtime, phase) = (life.agent, life.runtime, life.phase);
        // What a life emits may be received only once the next one has begun.
        let later = self.lives.iter().filter(|later| {
            (later.agent, later.runtime, later.phase) == (agent, runtime, phase)
                && later.from > life.from
        });
        let next = later.filter_map(|later| self.received_by(later.from)).min();
        let end = next.unwrap_or(self.end_of(phase));
        let from = self.received_by(life.from).unwrap_or(life.from).min(end);
        self.between(from, end).filter_map(move |(i, what)| match what {
            What::Received { runtime: r, event } | What::Telemetry { runtime: r, event }
                if *r == runtime
                    && event.agent() == Some(agent)
                    && self.w.seen[i].phase == phase =>
            {
                Some((i, &**event))
            }
            _ => None,
        })
    }

    /// Where the event that starts the life appended at `append` was received.
    fn received_by(&self, append: usize) -> Option<usize> {
        let event = self.appends.get(&append)?.events.first()?;
        self.between(append, self.w.seen.len()).find_map(|(i, what)| match what {
            What::Received { event: received, .. } => Arc::ptr_eq(received, event).then_some(i),
            _ => None,
        })
    }

    /// A model call ends as soon as its stream yields an error, whether or not the stream does.
    fn failed_streams(&self, life: &Life, found: &mut Found) {
        let ended = life.ended.unwrap_or(life.to).max(life.from);
        for (i, what) in self.between(life.from, ended) {
            if !matches!(what, What::StreamFailed { agent } if *agent == life.agent) {
                continue;
            }
            let later = self.between(i, self.w.seen.len()).find(|(j, _)| self.at(*j) > self.at(i));
            let Some((later, _)) = later else { continue };
            let ends = |(_, what): (usize, &What)| {
                matches!(what, What::LayerEnded { call, .. }
                if self.between(life.from, i).any(|(_, what)| {
                    matches!(what, What::LayerStarted { agent, call: c }
                        if (*agent, c) == (life.agent, call))
                }))
            };
            if self.w.seen[later].phase == life.phase && !self.between(i, later).any(ends) {
                let detail = format!(
                    "{}: its stream failed at #{i}, and its call goes on",
                    self.name(life.agent)
                );
                found.push(("model-call-ends", "late".into(), detail));
            }
        }
    }

    /// Each model call and tool call reported to start is reported to end, once.
    fn call_ends(&self, life: &Life, found: &mut Found) {
        if !self.done(life.phase) || life.finish.is_none() {
            return;
        }
        let name = self.name(life.agent);
        // A call that is parked as its agent finishes stays open, and is not reported to end.
        let stays = life.finish.map(|finish| self.kept_parked(life.agent, finish));
        let mut models: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
        let mut tools: BTreeMap<&str, (usize, usize, bool)> = BTreeMap::new();
        for (_, event) in self.yielded(life) {
            match event {
                Event::ModelCallStarted(started) => models.entry(started.call).or_default().0 += 1,
                Event::ModelCallCompleted(ended) => models.entry(ended.call).or_default().1 += 1,
                Event::ModelCallFailed(ended) => models.entry(ended.call).or_default().1 += 1,
                Event::ToolCallStarted(started) => {
                    let tool = tools.entry(&started.tool_use).or_default();
                    tool.0 += 1;
                    tool.2 |= started.origin != ToolCallOrigin::Model;
                }
                Event::ToolCallCompleted(ended) => {
                    let tool = tools.entry(&ended.tool_use).or_default();
                    tool.1 += 1;
                }
                _ => {}
            }
        }
        for (call, (starts, ends)) in models {
            if starts != 1 || ends != 1 {
                let detail =
                    format!("{name}: model call {call} starts {starts} times and ends {ends}");
                found.push(("model-call-ends", String::new(), detail));
            }
        }
        for (id, (starts, ends, invoked)) in tools {
            // A call stopped before it starts is only reported to end, and one whose result cannot
            // be journaled only to start.
            let failed = !invoked && life.failure.is_some();
            let left = usize::from(stays.as_ref().is_some_and(|stays| stays.contains(id)));
            if ends < starts && !failed && starts - ends > left || invoked && ends > starts {
                let detail =
                    format!("{name}: tool call {id} starts {starts} times and ends {ends}");
                found.push(("tool-call-ends", String::new(), detail));
            }
        }
    }

    /// Each attempt reported to start is journaled once, as the one that completed its call or as
    /// one discarded, and nothing else is.
    fn attempts_accounted(&self, life: &Life, found: &mut Found) {
        if !self.done(life.phase) || life.finish.is_none() || life.failure.is_some() {
            return;
        }
        let started = self.yielded(life).filter_map(|(_, event)| match event {
            Event::ModelAttemptStarted(attempt) => Some((attempt.call, attempt.attempt)),
            _ => None,
        });
        let mut started: Vec<_> = started.collect();
        let events = self.appends_of(life).flat_map(|(_, append)| &append.events);
        let mut journaled: Vec<_> = events
            .filter_map(|event| match &**event {
                Event::ModelCallCompleted(done) => Some((done.call, done.attempt?)),
                Event::ModelAttemptDiscarded(lost) => Some((lost.call, lost.attempt)),
                _ => None,
            })
            .collect();
        started.sort_unstable();
        journaled.sort_unstable();
        if started != journaled {
            let detail = format!(
                "{} started the attempts {started:?}, and journaled what {journaled:?} used",
                self.name(life.agent)
            );
            found.push(("attempts", "accounted".into(), detail));
        }
    }

    /// Each call of the provider is reported as an attempt, and one the provider fails as failed.
    fn attempts(&self, life: &Life, found: &mut Found) {
        if !self.done(life.phase) || life.finish.is_none() {
            return;
        }
        let end = life.ended.unwrap_or(life.to).max(life.from);
        let asked = self.between(life.from, end).filter(
            |(_, what)| matches!(what, What::ModelCall { agent, .. } if *agent == life.agent),
        );
        let refused = self.between(life.from, end).filter(
            |(_, what)| matches!(what, What::RefusedReasoning { agent, .. } if *agent == life.agent),
        );
        let refused = refused.count();
        let asked = asked.count() + refused;
        let faults = [Fault::Error, Fault::CutOff, Fault::LeftOpen, Fault::NoReply];
        let failing = self.count_of(life.agent, Io::Reply, &faults, life.from..end) + refused;
        let (mut started, mut failed) = (0, 0);
        for (_, event) in self.yielded(life) {
            match event {
                Event::ModelAttemptStarted(_) => started += 1,
                Event::ModelAttemptFailed(_) => failed += 1,
                _ => {}
            }
        }
        // One that is stopped may not get to the provider, or to its failure.
        let stopped = self.may_stop(life, end);
        let good = match stopped {
            true => started >= asked && failed <= failing,
            false => started == asked && failed == failing,
        };
        if !good {
            let detail = format!(
                "{}: the provider was called {asked} times and failed {failing}, reported were \
                 {started} attempts and {failed} failures",
                self.name(life.agent)
            );
            found.push(("model-attempts", String::new(), detail));
        }
    }

    /// A delivery the policy discards is reported as withdrawn if its sender had stopped waiting,
    /// and as discarded otherwise.
    fn drop_reasons(&self, life: &Life, found: &mut Found) {
        if !self.done(life.phase) || life.finish.is_none() || !self.is_moves(life.agent) {
            return;
        }
        let reasons = self.yielded(life).filter_map(|(_, event)| match event {
            Event::DeliveryDropped(dropped) if dropped.reason != DropReason::Finished => {
                Some(dropped.reason)
            }
            _ => None,
        });
        let reasons: Vec<DropReason> = reasons.collect();
        let end = life.ended.unwrap_or(life.to).max(life.from);
        let discards: Vec<(usize, &str)> = self
            .between(life.from, end)
            .filter_map(|(i, what)| match what {
                What::Discarded { agent, token } if *agent == life.agent => Some((i, &**token)),
                _ => None,
            })
            .collect();
        let good = |at: usize, token: &str, reason: DropReason| {
            let ended = self.between(0, self.w.seen.len()).find_map(|(i, what)| match what {
                What::Answered { token: t, .. } if t == token => Some(i),
                _ => None,
            });
            let requested = self
                .between(0, at)
                .any(|(_, what)| matches!(what, What::Requesting { token: t, .. } if t == token));
            // Both can happen at once.
            let over = ended.is_some_and(|ended| self.at(ended) <= self.at(at));
            let open = ended.is_none_or(|ended| self.at(ended) >= self.at(at));
            match reason {
                DropReason::Withdrawn => requested && over,
                _ => !requested || open,
            }
        };
        let same = reasons.len() == discards.len()
            && reasons.iter().zip(&discards).all(|(reason, (at, token))| good(*at, token, *reason));
        if !same {
            let detail = format!(
                "{}: its policy discarded {discards:?}, reported as {reasons:?}",
                self.name(life.agent)
            );
            found.push(("drop-reason", String::new(), detail));
        }
    }

    /// The subscription yields the text a model streams, in order, but maybe the last piece a
    /// stop kept from being read.
    fn deltas(&self, life: &Life, found: &mut Found) {
        if !self.done(life.phase) || life.finish.is_none() {
            return;
        }
        let layers = self.between(life.from, life.to).filter_map(|(_, what)| match what {
            What::LayerStarted { agent, call } if *agent == life.agent => Some(*call),
            _ => None,
        });
        let layers: BTreeSet<u64> = layers.collect();
        let cut = self.w.seen.iter().any(|seen| {
            matches!(&seen.what, What::LayerEnded { call, returned: false } if layers.contains(call))
        });
        let answer = |text: &str| text.split('.').next().map(str::to_string);
        let mut streamed: BTreeMap<_, Vec<&str>> = BTreeMap::new();
        for (_, what) in self.between(life.from, life.ended.unwrap_or(life.to).max(life.from)) {
            if let What::Streamed { agent, text } = what
                && *agent == life.agent
            {
                streamed.entry(answer(text)).or_default().push(text);
            }
        }
        let mut yielded: BTreeMap<_, Vec<&str>> = BTreeMap::new();
        for (_, event) in self.yielded(life) {
            if let Event::TextDelta(delta) = event {
                yielded.entry(answer(&delta.text)).or_default().push(&delta.text);
            }
        }
        for (answer, streamed) in streamed {
            let yielded = yielded.remove(&answer).unwrap_or_default();
            let but_last = &streamed[..streamed.len() - 1];
            if yielded != streamed && !(cut && yielded == but_last) {
                let detail = format!(
                    "{}: the model streamed {streamed:?}, and the subscription yielded {yielded:?}",
                    self.name(life.agent)
                );
                found.push(("deltas", String::new(), detail));
            }
        }
    }

    /// What a handle says of its agent: its history, its usage and its result.
    fn handles(&self, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let start = match &seen.what {
                What::Joined { start, .. } | What::Used { start, .. } => *start,
                What::Unjoined { agent } => {
                    if self.done(seen.phase) {
                        let detail = format!("{} finished, and no join returns", self.name(*agent));
                        found.push(("join", "never".into(), detail));
                    }
                    continue;
                }
                _ => continue,
            };
            let Some(life) = self.lives.iter().rfind(|life| life.asked == start && life.kept)
            else {
                continue;
            };
            if !self.is_sound(life) {
                continue;
            }
            match &seen.what {
                What::Joined { result, .. } => {
                    if let Some(wrong) = self.joined(life, i, result) {
                        let detail = format!("{}: {wrong}", self.name(life.agent));
                        found.push(("join", String::new(), detail));
                    }
                }
                What::Used { history, turn, .. } => {
                    let Some(finish) = life.finish.filter(|_| life.failure.is_none()) else {
                        continue;
                    };
                    let state = replay(self.records_to(life.agent, finish));
                    if texts(&state.history) != texts(history) || state.turn != *turn {
                        let detail = format!(
                            "{}: its handle says turn {turn} and {:?}, its journal turn {} and {:?}",
                            self.name(life.agent),
                            texts(history),
                            state.turn,
                            texts(&state.history)
                        );
                        found.push(("snapshot", String::new(), detail));
                    }
                }
                _ => {}
            }
        }
    }

    /// What a handle shows while its agent runs is the history as some write left it that had
    /// returned before that moment or was under way, and the usage of the replies in it.
    fn running_snapshots(&self, found: &mut Found) {
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Looked { agent, start, since, model_calls, history, turn } = &seen.what
            else {
                continue;
            };
            let life = self.lives.iter().rfind(|life| life.asked == *start && life.kept);
            // What a failed write kept is not shown.
            let good = |life: &&Life| {
                self.is_sound(life) && life.failure.is_none_or(|failure| failure > i)
            };
            let Some(life) = life.filter(good) else { continue };
            // The agent may be suspended between the return of a write and showing it.
            let moment = self
                .w
                .seen
                .partition_point(|other| (other.phase, other.at) < (seen.phase, self.at(*since)));
            // The handle is of that life, whoever ran the agent since, here or in another runtime.
            let to = life.finish.map_or(life.to, |finish| life.to.min(finish + 1));
            let mut earliest = self.told_of(&self.records_at(*agent, moment), moment);
            earliest.retain(|record| record.append < to);
            let mut appends: Vec<usize> = vec![earliest.last().map_or(0, |last| last.append)];
            let known = earliest.len();
            let mut latest = self.records_at(*agent, i);
            latest.retain(|record| record.append < to);
            appends.extend(latest.iter().skip(known).map(|record| record.append));
            let is = |append: &usize| {
                let state = replay(self.records_to(*agent, *append));
                state.turn == *turn
                    && state.history.len() == history.len()
                    && texts(&state.history) == texts(history)
            };
            if !appends.iter().any(is) {
                let detail = format!(
                    "{} showed turn {turn} and {:?} at #{i}, which its journal never held since \
                     #{since}",
                    self.name(*agent),
                    texts(history)
                );
                found.push(("snapshot", "running".into(), detail));
            }
            let (least, most) =
                (self.completed(life, moment).count(), self.completed(life, i).count());
            if !(least as u64..=most as u64).contains(model_calls) {
                let detail = format!(
                    "{} showed {model_calls} model calls at #{i}, and journaled {least} by \
                     #{since} and {most} by then",
                    self.name(*agent)
                );
                found.push(("usage", "running".into(), detail));
            }
        }
    }

    /// What is wrong with a join of `life` that returned `result` at `at`.
    fn joined(
        &self,
        life: &Life,
        at: usize,
        result: &Result<Arc<harness_core::Message>, harness_core::Error>,
    ) -> Option<String> {
        let Some((finish, done)) = life.finish.and_then(|f| Some((f, self.appends[&f].done?)))
        else {
            return Some(format!("a join returned at #{at}, before its finish was journaled"));
        };
        if done.0 > at {
            return Some(format!("a join returned at #{at}, before append #{finish} did"));
        }
        let Some(Event::AgentFinished(finished)) =
            self.appends[&finish].events.last().map(|e| &**e)
        else {
            return None;
        };
        let same = match result {
            _ if !done.1 => matches!(result, Err(harness_core::Error::Journal(_))),
            Ok(answer) => finished.message.as_ref() == Some(answer),
            Err(error) => finished.error.as_ref() == Some(&error.to_string()),
        };
        (!same).then(|| format!("a join returned {result:?}, and its finish says {finished:?}"))
    }

    /// The finish of an agent says what its policy returned and why it was cancelled, and that it
    /// failed if a write did.
    pub(super) fn results_of_policies(&mut self) {
        let mut found = Found::new();
        for life in self.sound() {
            let (Some(finish), Some(ended)) = (life.finish, life.ended) else { continue };
            let Some(Event::AgentFinished(finished)) =
                self.appends[&finish].events.last().map(|event| &**event)
            else {
                continue;
            };
            let What::PolicyEnded { result, cause, panicked, .. } = &self.w.seen[ended].what else {
                continue;
            };
            let name = self.name(life.agent);
            let failed = life.failure.filter(|failure| *failure < finish);
            let good = match (failed, result) {
                (Some(_), _) => finished.message.is_none() && finished.error.is_some(),
                (None, _) if *panicked => finished.error.is_some(),
                (None, Ok(answer)) => {
                    finished.message.as_ref() == Some(answer) && finished.error.is_none()
                }
                (None, Err(harness_core::Error::Cancelled)) => finished.error.is_some(),
                (None, Err(error)) => finished.error.as_ref() == Some(&error.to_string()),
            };
            if !good {
                let detail = format!(
                    "{name}: its policy returned {result:?}, append {failed:?} had failed, and it \
                     finished with {finished:?}"
                );
                found.push(("finish", "result".into(), detail));
            }
            if cause.is_some() && finished.cancel_cause != *cause {
                let detail = format!(
                    "{name}: its policy saw the cause {cause:?}, and its finish says {:?}",
                    finished.cancel_cause
                );
                found.push(("finish", "cause".into(), detail));
            }
        }
        for (check, tag, detail) in found {
            self.broke(check, tag, detail);
        }
    }

    /// Whether a cancel, rather than a shutdown or an interrupt, may have stopped `life` before
    /// `at`.
    pub(super) fn is_cancelled(&self, life: &Life, at: usize) -> bool {
        self.stops(life, at).iter().any(|(_, _, stop)| matches!(stop, Stopping::Cancel(_)))
            || self.test_agent_stopped(life, at)
            || self.belonging_to(life).into_iter().any(|over| {
                self.call_ended(over, at)
                    || over.agent != life.agent && over.ended.is_some_and(|ended| ended < at)
            })
    }

    /// Whether any runtime of `phase` had been told to shut down before `at`.
    pub(super) fn is_going_down(&self, runtime: usize, phase: usize, at: usize) -> bool {
        self.shutting_down(runtime, phase).is_some_and(|down| down < at)
    }

    /// The usage a handle reports with its descendants' is that of every model call journaled by
    /// them and it.
    pub(super) fn usage_of_trees(&mut self) {
        let mut found = Vec::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let What::Used { agent, start, with_descendants, .. } = seen.what else { continue };
            let Some(root) = self.lives.iter().rposition(|life| life.asked == start && life.kept)
            else {
                continue;
            };
            let mut tree = vec![root];
            let mut next = 0;
            while let Some(&at) = tree.get(next) {
                let over = &self.lives[at];
                let children = self.lives.iter().enumerate().filter(|(_, life)| {
                    life.parent == Some(over.agent)
                        && life.phase == over.phase
                        && life.from > over.from
                        && self.life_at(over.agent, life.from).is_some_and(|l| l.from == over.from)
                });
                tree.extend(children.map(|(at, _)| at));
                next += 1;
            }
            // A sub-agent of an agent that was resumed may be that of its earlier life.
            let unsure = |life: &Life| {
                let is = |l: &&Life| (l.agent, l.phase) == (life.agent, life.phase);
                self.lives.iter().filter(is).count() > 1
                    && self.lives.iter().any(|l| l.parent == Some(life.agent))
            };
            if tree.iter().any(|at| unsure(&self.lives[*at])) {
                continue;
            }
            let tree: Vec<&Life> = tree.into_iter().map(|at| &self.lives[at]).collect();
            if tree.iter().any(|life| !self.is_sound(life)) {
                continue;
            }
            let calls: usize = tree.iter().map(|life| self.completed(life, i).count()).sum();
            let calls = calls as u64;
            if calls != with_descendants {
                let detail = format!(
                    "{} reports {with_descendants} model calls with its descendants', and they \
                     journaled {calls}",
                    self.name(agent)
                );
                found.push(detail);
            }
        }
        for detail in found {
            self.broke("usage", "descendants", detail);
        }
    }

    /// What the model calls, and the replies of calls made elsewhere, used that `life` was told by
    /// `at` that it had journaled.
    pub(super) fn completed(
        &self,
        life: &Life,
        at: usize,
    ) -> impl Iterator<Item = harness_core::Usage> {
        self.told_to(life, at).filter_map(|event| match event {
            Event::ModelCallCompleted(completed) => Some(completed.usage),
            Event::MessageAppended(m) if is_elsewhere(&m.message) && !is_drawn(&m.message) => {
                m.usage
            }
            _ => None,
        })
    }

    /// The same for the attempts discarded.
    pub(super) fn discarded(
        &self,
        life: &Life,
        at: usize,
    ) -> impl Iterator<Item = harness_core::Usage> {
        self.told_to(life, at).filter_map(|event| match event {
            Event::ModelAttemptDiscarded(lost) => Some(lost.usage),
            _ => None,
        })
    }

    /// The events that `life` was told by `at` that it had journaled.
    fn told_to(&self, life: &Life, at: usize) -> impl Iterator<Item = &Event> {
        let told = move |(_, append): &(usize, &Append)| matches!(append.done, Some((done, true)) if done < at);
        let appends = self.appends_of(life).filter(told);
        appends.flat_map(|(_, append)| append.events.iter().map(|event| &**event))
    }

    /// The agents a cancel leaves running although they belong to the one it cancels.
    pub(super) fn cancels(&mut self) {
        let mut found = Vec::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            if let What::StartedAfter { stop, agent, tool_uses } = &seen.what {
                let returned = |(_, what): &(usize, &What)| matches!(what, What::Stopped { stop: s, .. } if s == stop);
                let returned = self.between(*stop, i).find(returned).map_or(i, |(at, _)| at);
                // It may have been resumed since, and the cancel was of the run before.
                let next =
                    |life: &Life| life.agent == *agent && (*stop..returned).contains(&life.from);
                if self.lives.iter().any(next) {
                    continue;
                }
                let detail = format!(
                    "{} was reported to start {tool_uses:?} after the cancel at #{stop} returned",
                    self.name(*agent)
                );
                found.push(("starts-calls", detail));
            }
            let What::Uncancelled { stop, settled, agents } = &seen.what else { continue };
            let What::Stopping { runtime, stop: Stopping::Cancel(cancelled) } =
                &self.w.seen[*stop].what
            else {
                continue;
            };
            for agent in agents {
                let Some(life) = self.life_of(*agent, *stop) else { continue };
                let over = self.belonging_to(life);
                // One that another stop is reaching is not cancelled again.
                let other = self.stops(life, i).iter().any(|(begun, ended, by)| {
                    // The shutdown a drop starts goes on after it.
                    begun != stop
                        && (matches!(by, Stopping::DropHarness)
                            || ended.is_none_or(|ended| ended > *stop))
                });
                let ending = over.iter().any(|life| life.ended.is_some_and(|ended| ended < i))
                    || over.iter().any(|life| self.call_ended(life, i));
                if over.iter().any(|life| life.agent == *cancelled)
                    && life.runtime == *runtime
                    && life.started.is_some_and(|started| started < *stop)
                    && !other
                    && !ending
                    && self.is_sound(life)
                {
                    let detail = format!(
                        "the cancel of {} at #{stop} returned before it reached {}",
                        self.name(*cancelled),
                        self.name(*agent)
                    );
                    found.push((if *settled { "missed" } else { "late" }, detail));
                }
            }
        }
        for (tag, detail) in found {
            self.broke("cancel", tag, detail);
        }
    }

    pub(super) fn name_of_all<'b>(
        &self,
        agents: impl IntoIterator<Item = &'b AgentId>,
    ) -> Vec<String> {
        agents.into_iter().map(|agent| self.name(*agent)).collect()
    }
}
