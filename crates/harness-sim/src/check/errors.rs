//! That each call fails only as its documentation says, and a session's never for tool uses that
//! were to be answered.

use harness_core::Error;
use harness_core::Event;

use super::Checker;
use super::Life;
use crate::policy::REFUSED_PUSH;
use crate::policy::TRY;
use crate::world::Outcome;
use crate::world::What;

/// Whether the documentation of the session's `call`, or that of the session, names `error`.
fn of_session(call: &str, error: &Error) -> bool {
    match error {
        // Of a failed write or a stopped agent, for every operation.
        Error::Journal(_) | Error::Cancelled => call != TRY,
        Error::Closed => matches!(call, "recv" | TRY),
        Error::Interrupted => !matches!(call, "push" | REFUSED_PUSH | "checkpoint" | TRY),
        Error::UnansweredToolUses(_) => !matches!(call, "sample" | "dispatch" | "recv" | TRY),
        Error::StaleCheckpoint => call == "checkpoint",
        Error::Failed(_) => !matches!(call, "dispatch" | "recv" | TRY),
        // The error of a middleware too.
        Error::Provider(_) | Error::Io(_) => matches!(call, "call" | "step" | "sample"),
        _ => false,
    }
}

/// Whether the documentation of `call`, one that is not of a session, names `error`.
fn of_others(call: &str, error: &Error) -> bool {
    match call {
        "send" => matches!(error, Error::Unreachable(_) | Error::Failed(_)),
        "stop" => matches!(error, Error::Unreachable(_) | Error::Failed(_)),
        "reply" => matches!(error, Error::RequestWithdrawn | Error::Failed(_)),
        "record" => matches!(error, Error::Journal(_) | Error::Closed),
        "wait" => matches!(
            error,
            Error::Closed | Error::Cancelled | Error::Interrupted | Error::Journal(_)
        ),
        "parked" => matches!(error, Error::Failed(_) | Error::Cancelled | Error::Journal(_)),
        "request" => matches!(
            error,
            Error::NoReply(_)
                | Error::ErrorReply(_)
                | Error::TimedOut
                | Error::Cancelled
                | Error::Closed
                | Error::RequestToSelf
                | Error::RequestCycle(_)
                | Error::Failed(_)
                | Error::Unreachable(_)
        ),
        _ => false,
    }
}

impl Checker<'_> {
    pub(super) fn refusals(&mut self) {
        let mut found = Vec::new();
        for (i, seen) in self.w.seen.iter().enumerate() {
            let (call, error, documented) = match &seen.what {
                What::SessionEnded { agent, call, error: Some(error), .. } => {
                    if let Error::UnansweredToolUses(_) = error
                        && let Some(life) = self.life_of(*agent, i)
                        && let Some(dispatched) = self.answered(life, i)
                    {
                        let detail = format!(
                            "{}: the {call} that ended at #{i} says `{error}`, after #{dispatched} \
                             was to answer them",
                            self.name(*agent)
                        );
                        found.push(("still-open".to_string(), detail));
                    }
                    (*call, error, of_session(call, error))
                }
                // `errors` names this one.
                What::Awaited { result: Outcome::Err(Error::Failed(why)), .. }
                    if why.contains("dropped before") =>
                {
                    continue;
                }
                What::Awaited { result: Outcome::Err(error), .. } => {
                    ("wait", error, of_others("wait", error))
                }
                What::ParkEnded { result: Outcome::Err(error), .. } => {
                    ("parked", error, of_others("parked", error))
                }
                What::Answered { result: Outcome::Err(error), .. } => {
                    ("request", error, of_others("request", error))
                }
                What::Refused { call, error } => (*call, error, of_others(call, error)),
                _ => continue,
            };
            if !documented {
                let detail = format!("{call} failed with `{error}` at #{i}");
                found.push((format!("of-{}", call.replace(' ', "-")), detail));
            }
        }
        for (tag, detail) in found {
            self.broke("error", tag, detail);
        }
    }

    /// The dispatch or step of `life` that was to answer the tool uses of its last reply before
    /// the operation that ended at `at` began, whether it returned or was dropped.
    fn answered(&self, life: &Life, at: usize) -> Option<usize> {
        // Those of one agent in two runtimes are not told apart.
        if self.shared.contains(&life.agent) {
            return None;
        }
        if self.is_stopped(life, at) || life.failure.is_some_and(|failure| failure < at) {
            return None;
        }
        let What::SessionEnded { op, .. } = &self.w.seen[at].what else { return None };
        let begins = |what: &What| matches!(what, What::Session { agent, op: o, .. } if *agent == life.agent && o == op);
        let begun = self.between(life.from, at).find(|(_, what)| begins(what))?.0;
        let replied = self.appends_of(life).filter(|(at, append)| {
            *at < begun
                && append.events.iter().any(|event| {
                    matches!(&**event, Event::MessageAppended(m)
                        if !m.message.tool_uses().is_empty())
                })
        });
        let replied = replied.map(|(at, _)| at).last();
        let (mut open, mut over) = (Vec::new(), None);
        for (i, what) in self.between(life.from, begun) {
            match what {
                // A step dispatches only the reply it appends.
                What::Session { agent, call, op }
                    if *agent == life.agent
                        && (*call == "dispatch" && replied.is_none_or(|replied| replied < i)
                            || *call == "step" && replied.is_some_and(|replied| replied > i)) =>
                {
                    open.push(*op);
                }
                What::SessionEnded { op, .. } | What::SessionDropped { op, .. }
                    if open.contains(op) && replied.is_none_or(|replied| replied < i) =>
                {
                    over = Some(i);
                }
                _ => {}
            }
        }
        over
    }
}
