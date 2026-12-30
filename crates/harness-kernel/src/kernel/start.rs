//! Spawning and resuming.

use super::Phase;
use super::Resume;
use super::Stage;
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
use crate::io::Reread;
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
        first: u64,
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
        match self.plan_resume(op, first, journal, seed) {
            Ok((history, resume)) => {
                self.phase = Phase::Starting;
                self.history = history;
                self.resume = Some(resume);
                let items = one(agent(Entry::Spawned { resumed: true }));
                self.enqueue(items, Then::Claimed { op });
            }
            Err(broken) => tell(out, op, Err(Error::Invalid(broken))),
        }
    }

    /// The history `journal` gives, and what is left to do, provided `seed` may follow it.
    pub(super) fn plan_resume(
        &self,
        op: Ticket,
        first: u64,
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
        let stage = Stage::Claiming;
        let resume = Resume { op, first, seed, stage, answer, recovering: Vec::new() };
        Ok((history, resume))
    }

    pub(super) fn reread(&mut self, reread: Option<Reread>, out: &mut Vec<Effect>) {
        let Some(resume) = &mut self.resume else { return };
        if resume.stage != Stage::Rereading {
            return;
        }
        let op = resume.op;
        let error = match reread {
            None => Error::Journal,
            // The one later record is this resume's spawn.
            Some(reread) if reread.first == resume.first && reread.later == 1 => {
                resume.stage = Stage::Recovering;
                if self.stop.is_none() {
                    for call in resume.answer.iter() {
                        out.push(Effect::Recover(*call));
                    }
                    resume.recovering = resume.answer.clone();
                }
                return;
            }
            Some(_) => Error::Stale,
        };
        tell(out, op, Err(error));
        self.over(false, out);
    }

    pub(super) fn recovered(&mut self, call: CallId) {
        if let Some(resume) = &mut self.resume {
            resume.recovering = without(&resume.recovering, call);
        }
    }

    /// Once nothing is recovering, answer the calls and append the seed.
    pub(super) fn finish_resume(&mut self, out: &mut Vec<Effect>) {
        let Some(mut resume) = self.resume.take() else { return };
        if resume.stage != Stage::Recovering || !resume.recovering.is_empty() {
            self.resume = Some(resume);
            return;
        }
        let mut items = Vec::new();
        if !resume.answer.is_empty() {
            let answer = drain(&mut resume.answer);
            items.push(Item { entry: results(answer), source: Source::Recovered });
        }
        give(&mut items, resume.op, drain(&mut resume.seed));
        if items.is_empty() {
            self.run(resume.op, out);
        } else {
            resume.stage = Stage::Appending;
            self.enqueue(items, Then::Resumed { op: resume.op });
            self.resume = Some(resume);
        }
    }

    pub(super) fn run(&mut self, op: Ticket, out: &mut Vec<Effect>) {
        self.phase = Phase::Running;
        self.resume = None;
        tell(out, op, Ok(Outcome::Completed));
    }
}
