//! Spawning and resuming.

use super::Phase;
use super::Resume;
use super::State;
use super::Then;
use super::agent;
use super::check_all;
use super::drain;
use super::give;
use super::one;
use super::results;
use super::tell;
use crate::ids::CallId;
use crate::ids::Ticket;
use crate::ids::has;
use crate::ids::without;
use crate::io::Effect;
use crate::io::Error;
use crate::io::Item;
use crate::io::Outcome;
use crate::io::Source;
use crate::rules::Entry;
use crate::rules::History;
use crate::rules::Invalid;
use crate::rules::Message;
use crate::rules::replay;

impl State {
    pub(super) fn spawn(&mut self, op: Ticket, seed: Vec<Message>, out: &mut Vec<Effect>) {
        if self.phase != Phase::New {
            tell(out, op, Err(Error::Closed));
        } else if let Some(cause) = self.stop {
            tell(out, op, Err(Error::Stopped(cause)));
        } else if let Err(broken) = check_all(&self.history, &seed) {
            tell(out, op, Err(Error::Invalid(broken)));
        } else {
            self.phase = Phase::Starting;
            let mut items = one(agent(Entry::Spawned { resumed: false }));
            give(&mut items, op, seed);
            self.enqueue(items, Then::Spawned { op });
        }
    }

    pub(super) fn start_resume(
        &mut self,
        op: Ticket,
        journal: &[Entry],
        seed: Vec<Message>,
        out: &mut Vec<Effect>,
    ) {
        if self.phase != Phase::New {
            tell(out, op, Err(Error::Closed));
            return;
        }
        if let Some(cause) = self.stop {
            tell(out, op, Err(Error::Stopped(cause)));
            return;
        }
        match self.plan_resume(op, journal, seed) {
            Ok((history, resume)) => {
                self.phase = Phase::Starting;
                self.history = history;
                for call in resume.recovering.iter() {
                    out.push(Effect::Recover(*call));
                }
                self.resume = Some(resume);
            }
            Err(broken) => tell(out, op, Err(Error::Invalid(broken))),
        }
    }

    /// The history `journal` gives, and what is left to do, provided `seed` may follow it.
    pub(super) fn plan_resume(
        &self,
        op: Ticket,
        journal: &[Entry],
        seed: Vec<Message>,
    ) -> Result<(History, Resume), Invalid> {
        let history = replay(journal)?;
        let mut answer = Vec::new();
        for call in history.open().iter() {
            if !(self.keep_parked && has(history.parked(), *call)) {
                answer.push(*call);
            }
        }
        let mut answered = history.clone();
        if !answer.is_empty()
            && let Err(rule) = answered.apply(&results(answer.clone()))
        {
            return Err(Invalid { at: 0, rule });
        }
        check_all(&answered, &seed)?;
        let recovering = answer.clone();
        Ok((history, Resume { op, seed, answer, recovering }))
    }

    pub(super) fn recovered(&mut self, call: CallId) {
        if let Some(resume) = &mut self.resume {
            resume.recovering = without(&resume.recovering, call);
        }
    }

    /// Once nothing is recovering, write the spawn, the results and the seed as one, so that the
    /// journal takes the whole resume or none of it.
    pub(super) fn finish_resume(&mut self) {
        let Some(mut resume) = self.resume.take() else { return };
        if !resume.recovering.is_empty() {
            self.resume = Some(resume);
            return;
        }
        let mut items = one(agent(Entry::Spawned { resumed: true }));
        if !resume.answer.is_empty() {
            let answer = drain(&mut resume.answer);
            items.push(Item { entry: results(answer), source: Source::Recovered });
        }
        give(&mut items, resume.op, drain(&mut resume.seed));
        self.enqueue(items, Then::Resumed { op: resume.op });
    }

    pub(super) fn run(&mut self, op: Ticket, out: &mut Vec<Effect>) {
        self.phase = Phase::Running;
        tell(out, op, Ok(Outcome::Completed));
    }
}
