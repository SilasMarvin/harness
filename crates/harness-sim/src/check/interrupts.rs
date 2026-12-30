//! What whoever interrupts an agent is promised.

use std::sync::Arc;

use harness_core::Error;
use harness_core::Event;
use harness_core::Role;
use harness_core::StopReason;

use super::Checker;
use super::Life;
use crate::policy::WAIT;
use crate::world::Stopping;
use crate::world::What;
use crate::world::message;

/// An interrupt of an agent that ran.
struct Interrupt {
    begun: usize,
    /// Whether it came while its policy surely ran.
    sure: bool,
    ended: usize,
    note: Option<String>,
    /// Whether the agent was listed as waiting for input when it came.
    waiting: Option<bool>,
}

/// A call of the session by one of the simulator's own policies.
struct Op<'a> {
    call: &'static str,
    begun: usize,
    /// Where it returned or was dropped.
    ended: Option<usize>,
    error: Option<&'a Error>,
    dropped: bool,
}

impl Op<'_> {
    fn is_wait(&self) -> bool {
        matches!(self.call, "recv" | WAIT)
    }

    fn is_interrupted(&self) -> bool {
        matches!(self.error, Some(Error::Interrupted))
    }

    /// Whether it was under way at any time from `from` to `to`.
    fn overlaps(&self, from: usize, to: usize) -> bool {
        self.begun < to && self.ended.is_none_or(|ended| ended > from)
    }
}

type Found = Vec<(&'static str, String)>;

impl Checker<'_> {
    pub(super) fn reported_interrupts(&mut self) {
        let mut found = Found::new();
        for life in self.sound() {
            let (Some(started), Some(ended)) = (life.started, life.ended) else { continue };
            let interrupts = self.interrupts_of(life, started, ended);
            let ops = self.ops(life);
            self.notes(life, &interrupts, &ops, &mut found);
            self.cut_off_replies(life, &ops, &mut found);
            if self.is_moves(life.agent) {
                self.next_op_reports(life, &interrupts, &ops, &mut found);
                self.waits(life, &interrupts, &ops, &mut found);
                self.stale(life, &interrupts, &ops, &mut found);
                self.journaled_by_return(life, &ops, &mut found);
                self.replies_asked(life, &ops, &mut found);
            } else {
                self.work_stops(life, &interrupts, &mut found);
            }
        }
        for (tag, detail) in found {
            let check = if tag == "reply-unasked" { "model" } else { "interrupt" };
            self.broke(check, tag, detail);
        }
    }

    /// The interrupts of `life`, whose policy ran from `started` to `ended`.
    fn interrupts_of(&self, life: &Life, started: usize, ended: usize) -> Vec<Interrupt> {
        let mut interrupts = Vec::new();
        // One can come as soon as the agent is being started.
        for (begun, what) in self.between(life.asked, ended) {
            let What::Stopping { runtime, stop: Stopping::Interrupt(agent, note) } = what else {
                continue;
            };
            if *agent == life.agent && *runtime == life.runtime {
                let returned = self.stopped_at(begun);
                let returned = returned.unwrap_or(self.w.seen.len());
                let waiting =
                    self.between(returned, self.w.seen.len()).find_map(|(_, what)| match what {
                        What::Interrupted { stop, waiting, .. } if *stop == begun => Some(*waiting),
                        _ => None,
                    });
                interrupts.push(Interrupt {
                    begun,
                    sure: begun > started && returned < ended,
                    ended: returned,
                    note: note.as_ref().map(|note| message(note)),
                    waiting: waiting.flatten(),
                });
            }
        }
        interrupts
    }

    fn ops(&self, life: &Life) -> Vec<Op<'_>> {
        let mut ops: Vec<Op<'_>> = Vec::new();
        for (i, what) in self.between(life.from, life.ended.unwrap_or(life.to).max(life.from)) {
            let (agent, call, error, dropped) = match what {
                What::Session { agent, call } if *agent == life.agent => {
                    ops.push(Op { call, begun: i, ended: None, error: None, dropped: false });
                    continue;
                }
                What::SessionEnded { agent, call, error } => (agent, call, error.as_ref(), false),
                What::SessionDropped { agent, call } => (agent, call, None, true),
                _ => continue,
            };
            let open = |op: &&mut Op<'_>| op.call == *call && op.ended.is_none();
            if *agent == life.agent
                && let Some(op) = ops.iter_mut().find(open)
            {
                (op.ended, op.error, op.dropped) = (Some(i), error, dropped);
            }
        }
        ops
    }

    /// Whether something else than an interrupt may have ended the work of `life` before `at`: a
    /// stop, or a write that failed.
    fn is_over(&self, life: &Life, at: usize) -> bool {
        self.is_stopped(life, at) || life.failure.is_some_and(|failure| failure < at)
    }

    /// Whether `interrupt` surely found work in progress, which nothing dropped before `until`.
    fn stops_work(&self, life: &Life, it: &Interrupt, ops: &[Op<'_>], until: usize) -> bool {
        if !it.sure {
            return false;
        }
        if self.is_moves(life.agent) {
            return !ops.iter().any(|op| op.is_wait() && op.overlaps(it.begun, until))
                && self.works(life, ops, it.begun);
        }
        it.waiting == Some(false) && !self.serves(life.agent)
    }

    /// Whether the policy of `life`, one of the simulator's own, surely had work at `at`, when it
    /// does not wait for input. Work begins with a delivery it takes or with the first operation
    /// after a wait.
    fn works(&self, life: &Life, ops: &[Op<'_>], at: usize) -> bool {
        let waits = ops.iter().filter(|op| op.is_wait() && op.begun < at);
        let Some(over) = waits.filter_map(|op| op.ended).max() else { return true };
        let took = |op: &Op<'_>| {
            op.call == "recv" && op.ended == Some(over) && op.error.is_none() && !op.dropped
        };
        let shows = |what: &What| match what {
            What::ContextUpdate { agent }
            | What::LayerStarted { agent, .. }
            | What::ToolStarted { agent, .. }
            | What::ModelCall { agent, .. } => *agent == life.agent,
            _ => false,
        };
        ops.iter().any(|op| {
            let begins = !op.is_wait() && op.begun < at;
            let goes_on = op.ended.is_none_or(|ended| ended > over);
            // An operation begins some time after it is seen to.
            let begun = op.ended.is_some_and(|ended| ended < at)
                || self.between(op.begun, at).any(|(_, what)| shows(what));
            took(op) || begins && goes_on && begun
        })
    }

    /// The first session call that needs the model or a tool after an interrupt of work in progress
    /// reports it.
    fn next_op_reports(
        &self,
        life: &Life,
        interrupts: &[Interrupt],
        ops: &[Op<'_>],
        found: &mut Found,
    ) {
        for it in interrupts {
            if !self.stops_work(life, it, ops, it.ended) {
                continue;
            }
            for op in ops {
                let Some(ended) = op.ended else { break };
                // It may have come before that report, of an interrupt it then did not add to.
                if op.is_interrupted() && ended > it.begun {
                    break;
                }
                if ended < it.ended {
                    continue;
                }
                if op.dropped || op.is_interrupted() || self.is_over(life, ended) {
                    break;
                }
                let runs_tool = || {
                    self.between(op.begun, ended).any(|(_, what)| {
                        matches!(what, What::ToolStarted { agent, invoked: false, .. }
                            if *agent == life.agent)
                    })
                };
                let must_report = match op.call {
                    "recv" | WAIT => {
                        let closed = self.closes(life.agent, life.phase, op.begun);
                        let closed =
                            closed.filter_map(|(_, done)| done).any(|done| done < op.begun);
                        if op.begun < it.ended || !closed {
                            break;
                        }
                        true
                    }
                    "build_request" | "call" | "step" | "sample" => {
                        !matches!(op.error, Some(Error::UnansweredToolUses(_)))
                    }
                    "dispatch" => runs_tool(),
                    _ => false,
                };
                if op.begun > it.ended && must_report {
                    let detail = format!(
                        "{}: the interrupt at #{} is not reported by the {} at #{}",
                        self.name(life.agent),
                        it.begun,
                        op.call,
                        op.begun
                    );
                    found.push(("ignored", detail));
                    break;
                }
            }
        }
    }

    /// A wait for input is interrupted only once the inbox is closed, and an agent is listed as
    /// waiting while it waits and only then.
    fn waits(&self, life: &Life, interrupts: &[Interrupt], ops: &[Op<'_>], found: &mut Found) {
        let name = self.name(life.agent);
        for op in ops.iter().filter(|op| op.is_wait() && op.is_interrupted()) {
            let Some(ended) = op.ended else { continue };
            let closed = self.closes(life.agent, life.phase, ended).next().is_some();
            if !closed && !self.is_stopped(life, ended) {
                let detail = format!(
                    "{name}: an interrupt ended its wait for input at #{ended}, with its inbox open"
                );
                found.push(("of-a-wait", detail));
            }
        }
        for it in interrupts.iter().filter(|it| it.sure) {
            let Some(waiting) = it.waiting else { continue };
            let waits = |op: &&Op<'_>| {
                op.is_wait()
                    && self.at(op.begun) < self.at(it.begun)
                    && op.ended.is_none_or(|ended| self.at(ended) > self.at(it.ended))
            };
            // Beside an operation it waits, and has work.
            let works = |op: &&Op<'_>| !op.is_wait() && op.overlaps(it.begun, it.ended);
            let sure = ops.iter().any(|op| waits(&op)) && !ops.iter().any(|op| works(&op));
            // It was asked just before the interrupt, and again just after.
            let maybe = ops.iter().any(|op| {
                op.is_wait()
                    && self.at(op.begun) <= self.at(it.ended)
                    && op.ended.is_none_or(|ended| self.at(ended) >= self.at(it.begun))
            });
            if sure && !waiting && !self.is_stopped(life, it.ended) || waiting && !maybe {
                let detail =
                    format!("{name} is listed as waiting for input at #{}: {waiting}", it.begun);
                found.push(("waiting", detail));
            }
        }
    }

    /// A wait for input with the inbox open drops an interrupt that nothing reported before it.
    fn stale(&self, life: &Life, interrupts: &[Interrupt], ops: &[Op<'_>], found: &mut Found) {
        for op in ops.iter().filter(|op| op.is_interrupted()) {
            let Some(ended) = op.ended.filter(|ended| !self.is_stopped(life, *ended)) else {
                continue;
            };
            let waited = ops.iter().rfind(|wait| {
                wait.is_wait()
                    && wait.begun < op.begun
                    && wait.ended.is_some_and(|over| {
                        // Beside an operation it ends no work.
                        let beside = |op: &Op<'_>| !op.is_wait() && op.overlaps(over, over);
                        over < op.begun && !ops.iter().any(beside)
                    })
                    && self.closes(life.agent, life.phase, wait.begun + 1).next().is_none()
            });
            let Some(waited) = waited else { continue };
            // The wait begins some time after it is seen to.
            if !interrupts.iter().any(|it| it.ended > waited.begun && it.begun < ended) {
                let detail = format!(
                    "{}: the {} at #{} reports an interrupt from before the wait at #{}",
                    self.name(life.agent),
                    op.call,
                    op.begun,
                    waited.begun
                );
                found.push(("stale", detail));
            }
        }
    }

    /// Only `call` and `step` append a reply: one if it returns, and if it fails none but the one
    /// an interrupt cut off.
    fn replies_asked(&self, life: &Life, ops: &[Op<'_>], found: &mut Found) {
        let replies: Vec<(usize, &StopReason)> = self
            .appends_of(life)
            .flat_map(|(at, append)| append.events.iter().map(move |event| (at, &**event)))
            .filter_map(|(at, event)| match event {
                Event::MessageAppended(m) => m.stop.as_ref().map(|stop| (at, stop)),
                _ => None,
            })
            .collect();
        let calls = || ops.iter().filter(|op| matches!(op.call, "call" | "step"));
        let within = |op: &Op<'_>, at: usize| {
            // The reply of a dropped call may be journaled until the next operation goes on.
            let next = || {
                let after = ops
                    .iter()
                    .filter(|next| !next.is_wait() && next.begun > op.begun && !next.dropped);
                after.filter_map(|next| next.ended).min()
            };
            let end = if op.dropped { next() } else { op.ended };
            op.begun < at && end.is_none_or(|end| at < end)
        };
        let name = self.name(life.agent);
        let fails = life.failure.unwrap_or(usize::MAX);
        for (at, stop) in replies.iter().filter(|(at, _)| *at < fails) {
            if !calls().any(|op| within(op, *at)) {
                let detail =
                    format!("{name}: append #{at} holds a reply, {stop:?}, no call asked for");
                found.push(("reply-unasked", detail));
            }
        }
        for op in calls().filter(|op| !op.dropped) {
            let Some(ended) = op.ended.filter(|ended| *ended < fails) else { continue };
            let mut mine = replies.iter().filter(|(at, _)| within(op, *at));
            let good = match op.error {
                None => {
                    mine.clone().count() == 1 && mine.all(|(_, s)| **s != StopReason::Interrupted)
                }
                Some(Error::Interrupted) => mine.count() <= 1,
                // The dispatch of a step can fail once its reply is there.
                Some(_) if op.call == "step" => mine.all(|(_, s)| **s != StopReason::Interrupted),
                Some(_) => mine.next().is_none(),
            };
            if !good {
                let detail = format!(
                    "{name}: the {} at #{} ended at #{ended} with {:?}, and appended {:?}",
                    op.call,
                    op.begun,
                    op.error,
                    replies.iter().filter(|(at, _)| within(op, *at)).collect::<Vec<_>>()
                );
                found.push(("reply-unasked", detail));
            }
        }
    }

    /// Whatever reports an interrupt does so once it is journaled, whether it had begun before the
    /// interrupt or just after.
    fn journaled_by_return(&self, life: &Life, ops: &[Op<'_>], found: &mut Found) {
        for op in ops.iter().filter(|op| op.is_interrupted()) {
            let Some(ended) = op.ended else { continue };
            let journaled = self.appends_of(life).any(|(_, append)| {
                append.done.is_some_and(|(done, ok)| ok && op.begun < done && done < ended)
                    && append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)))
            });
            if !journaled {
                let detail = format!(
                    "{}: the {} at #{} reports an interrupt that was not journaled meanwhile",
                    self.name(life.agent),
                    op.call,
                    op.begun
                );
                found.push(("late", detail));
            }
        }
    }

    /// An interrupt that cuts off a call of a policy which is not the simulator's own is journaled
    /// before its next model call, and a policy that never waits for input starts nothing after
    /// one without reporting it.
    fn work_stops(&self, life: &Life, interrupts: &[Interrupt], found: &mut Found) {
        for it in interrupts.iter().filter(|it| it.sure && it.waiting == Some(false)) {
            let end = life.ended.unwrap_or(life.to);
            let is_mine = |what: &What| {
                matches!(what, What::LayerStarted { agent, .. }
                    | What::ToolStarted { agent, invoked: false, .. } if *agent == life.agent)
            };
            let cut = self.between(it.ended, end).find(|(_, what)| match what {
                What::LayerEnded { call, returned: false }
                | What::ToolEnded { call, result: None, .. } => {
                    self.between(life.from, it.begun).any(|(_, what)| match what {
                        What::LayerStarted { call: c, .. }
                        | What::ToolStarted { call: c, invoked: false, .. } => {
                            c == call && is_mine(what)
                        }
                        _ => false,
                    })
                }
                _ => false,
            });
            let next = self.between(it.ended, end).find(|(i, what)| {
                self.at(*i) > self.at(it.ended) && is_mine(what)
                    || matches!(what, What::ContextUpdate { agent } if *agent == life.agent)
            });
            let next = next.map(|(i, _)| i);
            let until = match (cut, next) {
                (Some((cut, _)), _) if !self.is_over(life, cut + 1) => {
                    next.or(life.finish).unwrap_or(end)
                }
                (_, Some(next))
                    if !self.serves(life.agent) && self.at(next) > self.at(it.ended) =>
                {
                    next
                }
                _ => continue,
            };
            let journaled = self.appends_of(life).any(|(at, append)| {
                at > it.begun
                    && at < until
                    && append.events.iter().any(|e| matches!(&**e, Event::AgentInterrupted(_)))
            });
            if !journaled && !self.is_over(life, until) {
                let detail = format!(
                    "{}: the interrupt at #{} is not journaled by #{until}",
                    self.name(life.agent),
                    it.begun
                );
                found.push(("unjournaled", detail));
            }
        }
    }

    /// The note an interrupt is journaled with is that of the interrupt which stopped the work, and
    /// the event says whether there is one.
    fn notes(&self, life: &Life, interrupts: &[Interrupt], ops: &[Op<'_>], found: &mut Found) {
        let name = self.name(life.agent);
        let mut used = Vec::new();
        let mut journaled = Vec::new();
        for (at, append) in self.appends_of(life) {
            for (n, event) in append.events.iter().enumerate() {
                let Event::AgentInterrupted(interrupted) = &**event else { continue };
                let before = n.checked_sub(1).map(|before| &*append.events[before]);
                let note = before.and_then(|before| match before {
                    Event::MessageAppended(m)
                        if m.message.role == Role::User && m.stop.is_none() =>
                    {
                        Some(message(&m.message))
                    }
                    _ => None,
                });
                if interrupted.note != note.is_some() {
                    let detail = format!(
                        "{name}: append #{at} journals an interrupt with note {}, after {note:?}",
                        interrupted.note
                    );
                    found.push(("note-flag", detail));
                }
                let mut earlier = interrupts.iter().filter(|it| it.begun < at);
                let of = match &note {
                    Some(note) => earlier.find(|it| it.note.as_ref() == Some(note)),
                    None => earlier.clone().find(|it| it.note.is_none()),
                };
                match of {
                    None if earlier.next().is_none() && note.is_none() => {}
                    None if note.is_none() && self.is_stopped(life, at) => {
                        let detail =
                            format!("{name}: append #{at} journals an interrupt nobody made");
                        found.push(("by-nobody", detail));
                    }
                    None => {
                        let detail =
                            format!("{name}: no interrupt before append #{at} had note {note:?}");
                        found.push(("note", detail));
                    }
                    Some(of) if note.is_some() => {
                        if used.contains(&of.begun) {
                            let detail = format!("{name}: append #{at} repeats note {note:?}");
                            found.push(("note", detail));
                        }
                        used.push(of.begun);
                        let first = interrupts.iter().find(|it| {
                            it.ended < of.begun
                                && self.stops_work(life, it, ops, at)
                                && !journaled.iter().any(|journaled| *journaled > it.begun)
                        });
                        if let Some(first) = first {
                            let detail = format!(
                                "{name}: append #{at} holds the note of the interrupt at #{}, and \
                                 the one at #{} came first",
                                of.begun, first.begun
                            );
                            found.push(("later-note", detail));
                        }
                    }
                    Some(_) => {}
                }
                journaled.push(at);
            }
        }
    }

    /// A model call an interrupt cut off keeps the text it had streamed.
    fn cut_off_replies(&self, life: &Life, ops: &[Op<'_>], found: &mut Found) {
        let is_interrupt =
            |event: &std::sync::Arc<Event>| matches!(&**event, Event::AgentInterrupted(_));
        for (at, append) in self.appends_of(life) {
            if !append.events.iter().any(is_interrupt) {
                continue;
            }
            let calls = |op: &Op<'_>| matches!(op.call, "call" | "step") && op.overlaps(at, at + 1);
            if self.is_moves(life.agent) && !ops.iter().any(calls) {
                continue;
            }
            let Some((layer, call)) = self
                .between(life.from, at)
                .filter_map(|(i, what)| match what {
                    What::LayerStarted { agent, call } if *agent == life.agent => Some((i, *call)),
                    _ => None,
                })
                .last()
            else {
                continue;
            };
            let within = || self.between(layer, at);
            let asked =
                |what: &What| matches!(what, What::ModelCall { agent, .. } if *agent == life.agent);
            let cut = |what: &What| matches!(what, What::LayerEnded { call: c, returned: false } if *c == call);
            let since = |what: &What| match what {
                What::ToolStarted { agent, .. } => *agent == life.agent,
                What::Append { agent, events, .. } => {
                    let ends = |e: &Arc<Event>| matches!(**e, Event::AgentInterrupted(_));
                    *agent == life.agent && events.iter().any(ends)
                }
                _ => false,
            };
            if !within().any(|(_, what)| asked(what))
                || !within().any(|(_, what)| cut(what))
                || within().any(|(_, what)| since(what))
            {
                continue;
            }
            let pieces: Vec<&str> = within()
                .filter_map(|(_, what)| match what {
                    What::Streamed { agent, text } if *agent == life.agent => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let reply = append.events.iter().find_map(|event| match &**event {
                Event::MessageAppended(m) if m.stop == Some(StopReason::Interrupted) => {
                    Some(m.message.text())
                }
                _ => None,
            });
            // The call can be stopped before it reads the last piece.
            let whole = pieces.concat();
            let but_last = pieces[..pieces.len().saturating_sub(1)].concat();
            let reply = reply.unwrap_or_default();
            if reply != whole && reply != but_last {
                let detail = format!(
                    "{}: append #{at} keeps `{reply}` of the streamed {pieces:?}",
                    self.name(life.agent)
                );
                found.push(("streamed", detail));
            }
        }
    }
}
