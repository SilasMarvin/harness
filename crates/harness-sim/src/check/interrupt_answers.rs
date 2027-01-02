//! What whoever awaits an interrupt is told became of the work, and that it holds from then on.

use harness_core::AgentId;
use harness_core::Error;
use harness_core::Event;
use harness_core::Interrupt;

use super::Append;
use super::Checker;
use super::Life;
use super::Stored;
use super::of;
use crate::world::Stopping;
use crate::world::What;

/// An interrupt that was not refused.
struct Made {
    agent: AgentId,
    runtime: usize,
    begun: usize,
    /// Whether it was for one delivery.
    named: bool,
    /// Where its answer was seen.
    answer: Option<(usize, Result<Interrupt, Error>)>,
}

type Found = Vec<(&'static str, String)>;

fn interrupts(append: &Append) -> bool {
    append.events.iter().any(|event| matches!(&**event, Event::AgentInterrupted(_)))
}

/// Whether the history that `records` make has an interrupt, and nothing was appended since.
fn is_interrupted(records: &[&Stored]) -> bool {
    let last = records.iter().rev().find_map(|record| match &*record.event {
        Event::AgentInterrupted(_) => Some(true),
        Event::MessageAppended(_) => Some(false),
        Event::ContextCheckpoint(checkpoint) => Some(checkpoint.interrupted),
        _ => None,
    });
    last == Some(true)
}

impl Checker<'_> {
    pub(super) fn interrupt_answers(&mut self) {
        let mut found = Found::new();
        for made in self.made() {
            // One made before the inbox of a life was there came at what was there before, such as
            // a start that failed, which left no life.
            let lives = self.sound().filter(|life| {
                (life.agent, life.runtime) == (made.agent, made.runtime)
                    && (self.has_inbox_from(life)..life.to).contains(&made.begun)
            });
            let wrong: Vec<_> = lives.map(|life| self.wrong_answer(life, &made)).collect();
            if let Some(Some((tag, why))) = wrong.iter().find(|wrong| wrong.is_some())
                && wrong.iter().all(Option::is_some)
            {
                let (name, begun) = (self.name(made.agent), made.begun);
                found.push((*tag, format!("{name}: the interrupt at #{begun} {why}")));
            }
        }
        for (tag, detail) in found {
            self.broke("interrupt-answer", tag, detail);
        }
    }

    /// What is wrong with the answer of `made`, if it came at `life`.
    fn wrong_answer(&self, life: &Life, made: &Made) -> Option<(&'static str, String)> {
        let Some((at, result)) = &made.answer else {
            return self.ended_well(life).then(|| ("unanswered", "is not answered".into()));
        };
        let (tag, why) = match result {
            Ok(Interrupt::Stopped) => self.stopped_wrongly(life, made, *at),
            Ok(Interrupt::AlreadyOver) => self.over_wrongly(life, made, *at),
            // A resume that journaled nothing has no life, and may have been what it came at.
            Err(_) if self.is_resumed_between(life, *at) => None,
            Err(error) => self.failed_wrongly(life, error, *at),
        }?;
        Some((tag, format!("became {result:?} at #{at}: {why}")))
    }

    /// Whether a wait of `life` at `at` may be there for the report of an interrupt, as one on a
    /// closed inbox is. That may wait for what an operation the policy dropped has left.
    pub(super) fn is_to_report(&self, life: &Life, at: usize) -> bool {
        let closed = self.closes(life.agent, (life.phase, life.runtime), at).next().is_some();
        closed
            && self.made().iter().any(|made| {
                (made.agent, made.runtime) == (life.agent, life.runtime)
                    && (life.asked..at).contains(&made.begun)
                    && made.answer.as_ref().is_none_or(|(answered, _)| *answered > at)
            })
    }

    fn is_resumed_between(&self, life: &Life, at: usize) -> bool {
        self.between(life.from, at.min(life.to)).any(|(_, what)| {
            matches!(what, What::Resuming { runtime, agent, .. }
                if (*agent, *runtime) == (life.agent, life.runtime))
        })
    }

    fn made(&self) -> Vec<Made> {
        let mut all = Vec::new();
        for (begun, what) in self.between(0, self.w.seen.len()) {
            let What::Stopping { runtime, stop: Stopping::Interrupt(agent, _, of) } = what else {
                continue;
            };
            if self.stopped_at(begun).is_none() {
                continue;
            }
            let answer = self.between(begun, self.w.seen.len()).find_map(|(at, what)| match what {
                What::BecameOf { stop, result } if *stop == begun => Some((at, result.clone())),
                _ => None,
            });
            let named = of.is_some();
            all.push(Made { agent: *agent, runtime: *runtime, begun, named, answer });
        }
        all
    }

    /// The interrupt is in the journal, for the work the caller found or for work before it that
    /// nothing followed, and no run does any of that work again.
    fn stopped_wrongly(
        &self,
        life: &Life,
        made: &Made,
        at: usize,
    ) -> Option<(&'static str, String)> {
        let records = self.records_at(life.agent, at);
        let before = self.records_at(life.agent, made.begun).len();
        let since = records[before..].iter();
        let journaled = since.rev().any(|r| matches!(&*r.event, Event::AgentInterrupted(_)))
            || is_interrupted(&records[..before]);
        if !journaled {
            return Some(("not-durable", "the journal does not say so".into()));
        }
        let is_it = |r: &&Stored| matches!(&*r.event, Event::AgentInterrupted(_));
        let last = records.iter().rposition(is_it)?;
        let asked = |records: &[&Stored]| -> Vec<String> {
            let messages = records.iter().filter_map(|r| match &*r.event {
                Event::MessageAppended(appended) => Some(&appended.message),
                _ => None,
            });
            messages.flat_map(|m| m.tool_uses()).map(|tool_use| tool_use.id.clone()).collect()
        };
        // A model may use an id again.
        let all: Vec<&Stored> = of(&self.w.records, life.agent).collect();
        let later = asked(&all[last..]);
        let of_work: Vec<_> =
            asked(&records[..last]).into_iter().filter(|id| !later.contains(id)).collect();
        let again = self.between(at, self.w.seen.len()).find(|(_, what)| {
            matches!(what, What::ToolStarted { agent, tool_use: Some(id), invoked: false, .. }
                if *agent == life.agent && of_work.contains(id))
        });
        if let Some((again, _)) = again {
            return Some(("call-runs-again", format!("a call of the work starts at #{again}")));
        }
        // The simulator's own policies do what the plan says, whatever the session says.
        if self.is_moves(life.agent) || !is_interrupted(&records) {
            return None;
        }
        let next = self.lives.iter().filter(|next| next.agent == life.agent && next.from > at);
        for next in next {
            let call = self.between(next.from, next.to).find(
                |(_, what)| matches!(what, What::ModelCall { agent, .. } if *agent == life.agent),
            );
            let Some((call, _)) = call else { continue };
            return is_interrupted(&self.records_at(life.agent, call)).then(|| {
                ("model-runs-again", format!("the model is called at #{call}, without new input"))
            });
        }
        None
    }

    /// The agent waits for input or its message is in the journal, and no interrupt that ended the
    /// work is yet to be journaled.
    fn over_wrongly(&self, life: &Life, made: &Made, at: usize) -> Option<(&'static str, String)> {
        let not_kept = |append: &Append| append.kept.is_none_or(|(kept, _)| kept > at);
        let mut pending = self.appends_of(life).filter(|(asked, _)| *asked < made.begun);
        if let Some((append, _)) =
            pending.find(|(_, append)| interrupts(append) && not_kept(append))
        {
            let why = format!("append #{append}, which journals the interrupt before, is pending");
            return Some(("before-the-first", why));
        }
        // That one reached the work there was, which was not over before it had stopped.
        let first = self.made().into_iter().find(|first| {
            let reached = (first.agent, first.runtime) == (life.agent, life.runtime)
                && (life.asked..made.begun).contains(&first.begun)
                && !first.named
                && !made.named;
            reached
                && matches!(&first.answer, Some((stopped, Ok(Interrupt::Stopped)))
                    if self.at(*stopped) > self.at(at))
        });
        if let Some(first) = first {
            let why = format!("the interrupt at #{} then still stops the work", first.begun);
            return Some(("before-the-first", why));
        }
        let finish = life.finish.map(|finish| &self.appends[&finish]);
        let has_message = |append: &Append| {
            append.events.iter().any(|event| {
                matches!(&**event, Event::AgentFinished(finished) if finished.message.is_some())
            })
        };
        if let Some(finish) = finish.filter(|finish| finish.seen < made.begun)
            && (not_kept(finish) || finish.failed() || !has_message(finish))
        {
            let why = format!("its finish, append #{}, does not say that it is", finish.seen);
            return Some(("without-a-message", why));
        }
        let surely = |seen: usize| self.at(seen) < self.at(made.begun);
        let stopped = self
            .stops(life, made.begun)
            .into_iter()
            .any(|(begun, done, _)| begun > life.from && done.is_some_and(surely));
        let failed = self.failed_at(life).is_some_and(surely);
        let finished = finish.is_some_and(|finish| !not_kept(finish) && has_message(finish));
        ((stopped || failed) && !finished)
            .then(|| ("outlived", "the agent was ending, and did not finish with a message".into()))
    }

    /// The agent is gone, with that error, and its work is still to do.
    fn failed_wrongly(
        &self,
        life: &Life,
        error: &Error,
        at: usize,
    ) -> Option<(&'static str, String)> {
        let Some(finish) = life.finish.filter(|finish| *finish < at) else {
            // One that failed to start, or whose resume the journal failed, has none.
            let over = life.started.is_none() || life.failure.is_some_and(|failure| failure < at);
            return (!over).then(|| ("still-running", "the agent has not finished".into()));
        };
        let finish = &self.appends[&finish];
        let Some((done, ok)) = finish.done.filter(|(done, _)| *done < at) else {
            return Some(("still-running", "its finish is not journaled yet".into()));
        };
        let finished = finish.events.iter().find_map(|event| match &**event {
            Event::AgentFinished(finished) => Some(finished),
            _ => None,
        })?;
        if !ok || life.failure.is_some() {
            let journal = matches!(error, Error::Journal(_) | Error::HeldElsewhere(_));
            return (!journal).then(|| ("another-error", "a write had failed".into()));
        }
        if finished.error.as_deref() != Some(&*error.to_string()) {
            return Some(("another-error", format!("it finished with {:?}", finished.error)));
        }
        is_interrupted(&self.records_at(life.agent, done))
            .then(|| ("stopped", "the journal says that the work was interrupted".into()))
    }
}
